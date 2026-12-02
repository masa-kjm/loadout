use std::{
    collections::BTreeMap,
    io::{self, Write},
};

use super::{action_name, expected_category, json, observation, query_error};
use crate::{
    application::queries::{
        DiffReport, QueryError, StatusActual, StatusDesired, StatusRelationship, StatusReport,
        StatusResource, StatusUnavailable, TaskInspectionReport, TaskStatusResource,
    },
    cli::{
        args::{InspectionOutput, OutputFormat},
        task_observe::ObservationSummary,
    },
    domain::{
        desired::ResolvedResource,
        known::KnownResource,
        paths::ResolvedPath,
        plan::ActionKind,
        task::{TaskActual, TaskObservationSource},
    },
    inspection::{file_link::TargetInspectionError, task::TaskObservation},
    state::{
        operation::{OperationRecord, SkipReason},
        task_document::{TaskOperationDocument, TaskSkipReason},
        task_record::TaskActionStatusRecord,
    },
};

pub(super) struct Inspection<'a> {
    pub(super) profile_id: Option<&'a str>,
    pub(super) desired_error: Option<&'a QueryError>,
    pub(super) initialization_error: Option<&'a TargetInspectionError>,
    pub(super) rows: BTreeMap<&'a str, Row<'a>>,
    pub(super) operation: Option<Operation<'a>>,
    diff: bool,
}

#[derive(Default)]
pub(super) struct Row<'a> {
    pub(super) file: Option<&'a StatusResource>,
    pub(super) task: Option<&'a TaskStatusResource>,
    pub(super) task_observations: Vec<ObservationSummary>,
}

pub(super) struct FileObservation<'a> {
    pub(super) target: &'a ResolvedPath,
    pub(super) kind: &'static str,
    pub(super) source: TaskObservationSource,
    pub(super) actual: &'a StatusActual,
}

impl Row<'_> {
    pub(super) fn relationship(&self) -> StatusRelationship {
        use StatusRelationship::*;
        match (self.file, self.task) {
            (Some(_), Some(_)) => DefinitionChanged,
            (Some(file), None) => file.relationship(),
            (None, Some(task)) => match (&task.desired, &task.known, task.definitions_match) {
                (Some(_), None, _) => DesiredOnly,
                (None, Some(_), _) => KnownOnly,
                (Some(_), Some(_), Some(true)) => DefinitionsMatch,
                (Some(_), Some(_), _) => DefinitionChanged,
                (None, None, _) => unreachable!("task row needs a definition"),
            },
            (None, None) => unreachable!("inspection row needs a resource"),
        }
    }

    pub(super) fn file_observation(&self) -> Option<FileObservation<'_>> {
        let file = self.file?;
        let (target, kind, source) = if let Some(known) = &file.known {
            let kind = match known {
                KnownResource::FileLink(_) => "file_link",
                KnownResource::FileCopy(_) => "file_copy",
                KnownResource::DirectoryLink(_) => "directory_link",
            };
            (known.target_path(), kind, TaskObservationSource::Old)
        } else {
            let desired = file.desired.as_ref().expect("file row needs a definition");
            let kind = match desired {
                ResolvedResource::FileLink(_) => "file_link",
                ResolvedResource::FileCopy(_) => "file_copy",
                ResolvedResource::DirectoryLink(_) => "directory_link",
                ResolvedResource::Task(_) => unreachable!("file observation requires a file"),
            };
            (
                desired.target_path().expect("file target"),
                kind,
                TaskObservationSource::Desired,
            )
        };
        Some(FileObservation {
            target,
            kind,
            source,
            actual: &file.actual,
        })
    }

    fn expected(&self, diff: bool) -> bool {
        (diff || self.relationship() == StatusRelationship::DefinitionsMatch)
            && self.file.is_none_or(|file| {
                matches!(&file.actual, StatusActual::Available(actual) if expected_category(actual).is_some())
            })
            && self.task.is_none_or(|task| {
                (task.desired.is_none() || task.desired_actual == Some(TaskActual::Satisfied))
                    && (task.known.is_none() || task.known_actual == Some(TaskActual::Satisfied))
            })
    }
}

pub(super) fn relationship_name(relationship: StatusRelationship) -> &'static str {
    match relationship {
        StatusRelationship::DesiredOnly => "desired_only",
        StatusRelationship::KnownOnly => "known_only",
        StatusRelationship::DefinitionChanged => "definition_changed",
        StatusRelationship::DefinitionsMatch => "definitions_match",
    }
}

pub(super) struct Operation<'a> {
    pub(super) id: &'a str,
    pub(super) actions: Vec<OperationAction>,
}

pub(super) struct OperationAction {
    pub(super) action_id: String,
    pub(super) resource_id: String,
    pub(super) kind: ActionKind,
    pub(super) status: &'static str,
    pub(super) target_path: Option<ResolvedPath>,
    pub(super) skip_reason: Option<Skipped>,
}

pub(super) enum Skipped {
    Dependency(String),
    GlobalAbort(String),
}

fn operation_status_name(status: TaskActionStatusRecord) -> &'static str {
    match status {
        TaskActionStatusRecord::Pending => "pending",
        TaskActionStatusRecord::Running => "running",
        TaskActionStatusRecord::Succeeded => "succeeded",
        TaskActionStatusRecord::Failed => "failed",
        TaskActionStatusRecord::Skipped => "skipped",
        TaskActionStatusRecord::Uncertain => "uncertain",
        TaskActionStatusRecord::Resolved => "resolved",
    }
}

impl<'a> From<&'a OperationRecord> for Operation<'a> {
    fn from(operation: &'a OperationRecord) -> Self {
        let actions = operation
            .schedule()
            .iter()
            .map(|id| {
                let action = operation.action(id).expect("validated operation schedule");
                OperationAction {
                    action_id: id.as_str().to_owned(),
                    resource_id: action.resource_id().as_str().to_owned(),
                    kind: action.kind(),
                    status: operation_status_name(action.status().into()),
                    target_path: Some(action.target_path().clone()),
                    skip_reason: operation.skip_reason(id).map(|reason| match reason {
                        SkipReason::Dependency { blocking_action_id } => {
                            Skipped::Dependency(blocking_action_id.as_str().to_owned())
                        }
                        SkipReason::GlobalAbort {
                            initiating_action_id,
                        } => Skipped::GlobalAbort(initiating_action_id.as_str().to_owned()),
                    }),
                }
            })
            .collect();
        Self {
            id: operation.id().as_str(),
            actions,
        }
    }
}

impl<'a> TryFrom<&'a TaskOperationDocument> for Operation<'a> {
    type Error = io::Error;

    fn try_from(operation: &'a TaskOperationDocument) -> io::Result<Self> {
        let actions = operation
            .action_summaries()
            .map_err(io::Error::other)?
            .into_iter()
            .map(|action| OperationAction {
                action_id: action.id,
                resource_id: action.resource_id,
                kind: action.kind,
                status: operation_status_name(action.status),
                target_path: action.target_path,
                skip_reason: action.skip_reason.map(|reason| match reason {
                    TaskSkipReason::Dependency { blocking_action_id } => {
                        Skipped::Dependency(blocking_action_id)
                    }
                    TaskSkipReason::GlobalAbort {
                        initiating_action_id,
                    } => Skipped::GlobalAbort(initiating_action_id),
                }),
            })
            .collect();
        Ok(Self {
            id: operation.id(),
            actions,
        })
    }
}

fn file_rows(resources: &[StatusResource]) -> BTreeMap<&str, Row<'_>> {
    resources
        .iter()
        .map(|file| {
            (
                file.resource_id.as_str(),
                Row {
                    file: Some(file),
                    ..Row::default()
                },
            )
        })
        .collect()
}

pub(in crate::cli) fn diff(
    out: &mut impl Write,
    report: &DiffReport,
    output: InspectionOutput,
) -> io::Result<u8> {
    let inspection = Inspection {
        profile_id: None,
        desired_error: None,
        initialization_error: report.inspection_initialization_error.as_ref(),
        rows: file_rows(&report.resources),
        operation: report.active_operation.as_ref().map(Operation::from),
        diff: true,
    };
    inspection.render(out, output)?;
    Ok(u8::from(
        report.resources.iter().any(StatusResource::is_unavailable),
    ))
}

pub(in crate::cli) fn status(
    out: &mut impl Write,
    report: &StatusReport,
    output: InspectionOutput,
) -> io::Result<()> {
    let (profile_id, desired_error, rows) = match &report.desired {
        StatusDesired::Available {
            root_profile,
            resources,
        } => (Some(root_profile.as_str()), None, file_rows(resources)),
        StatusDesired::Unavailable(error) => (None, Some(error), BTreeMap::new()),
    };
    Inspection {
        profile_id,
        desired_error,
        initialization_error: report.inspection_initialization_error.as_ref(),
        rows,
        operation: report.active_operation.as_ref().map(Operation::from),
        diff: false,
    }
    .render(out, output)
}

pub(in crate::cli) fn task_inspection(
    out: &mut impl Write,
    report: &TaskInspectionReport,
    diff: bool,
    output: InspectionOutput,
    observed: &[ObservationSummary],
) -> io::Result<u8> {
    let mut rows = file_rows(&report.file_resources);
    let by_comparison: BTreeMap<_, _> = observed
        .iter()
        .map(|entry| ((entry.resource_id.as_str(), entry.source), entry))
        .collect();
    for task in &report.task_resources {
        let id = task.resource_id.as_str();
        let row = rows.entry(id).or_default();
        row.task = Some(task);
        for (source, actual) in [
            (TaskObservationSource::Desired, task.desired_actual),
            (TaskObservationSource::Old, task.known_actual),
        ] {
            if let Some(actual) = actual {
                let summary = by_comparison.get(&(id, source)).map_or_else(
                    || ObservationSummary::new(id, source, &TaskObservation::simple(actual)),
                    |entry| (*entry).clone(),
                );
                row.task_observations.push(summary);
            }
        }
    }
    Inspection {
        profile_id: report.root_profile.as_ref().map(|id| id.as_str()),
        desired_error: report.desired_error.as_ref(),
        initialization_error: report.inspection_initialization_error.as_ref(),
        rows,
        operation: report
            .active_operation
            .as_ref()
            .map(Operation::try_from)
            .transpose()?,
        diff,
    }
    .render(out, output)?;
    Ok(report.desired_error.as_ref().map_or_else(
        || u8::from(report.has_unavailable_observation),
        crate::cli::query_exit_code,
    ))
}

impl Inspection<'_> {
    fn render(&self, out: &mut impl Write, output: InspectionOutput) -> io::Result<()> {
        if output.format == OutputFormat::Json {
            return json::inspection(out, self, self.diff);
        }
        if let Some(profile_id) = self.profile_id {
            writeln!(out, "status profile: {profile_id}")?;
        }
        if let Some(error) = self.desired_error {
            writeln!(out, "desired_unavailable: {}", query_error(error))?;
        }
        if self.diff {
            writeln!(out, "Known resources: {}", self.rows.len())?;
        }
        let mut healthy = 0;
        for (id, row) in &self.rows {
            let expected = row.expected(self.diff);
            healthy += usize::from(expected);
            if !expected || output.verbose {
                row.render(out, id, self.diff, expected, self.initialization_error)?;
            }
        }
        if self.desired_error.is_none() {
            let label = if self.diff {
                "Expected observations"
            } else {
                "Healthy resources"
            };
            writeln!(out, "{label}: {healthy}.")?;
        }
        if let Some(operation) = &self.operation {
            let label = if self.diff {
                "active operation"
            } else {
                "active_operation"
            };
            writeln!(out, "{label}: {}", operation.id)?;
            for action in &operation.actions {
                write!(
                    out,
                    "  {}: {} {}",
                    action.action_id,
                    action_name(action.kind),
                    action.resource_id
                )?;
                if let Some(target) = &action.target_path {
                    write!(out, ": {target}")?;
                }
                write!(out, ": {}", action.status)?;
                if let Some(reason) = &action.skip_reason {
                    match reason {
                        Skipped::Dependency(id) => write!(out, " (dependency:{id})")?,
                        Skipped::GlobalAbort(id) => write!(out, " (global_abort:{id})")?,
                    }
                }
                writeln!(out)?;
            }
        }
        Ok(())
    }
}

impl Row<'_> {
    fn render(
        &self,
        out: &mut impl Write,
        id: &str,
        diff: bool,
        expected: bool,
        initialization_error: Option<&TargetInspectionError>,
    ) -> io::Result<()> {
        if diff {
            writeln!(out, "{id}:")?;
        } else {
            let conflict = if self.file.is_some() && self.task.is_some() {
                " (file/task type conflict)"
            } else {
                ""
            };
            writeln!(
                out,
                "{id}: desired-to-known: {}{conflict}",
                relationship_name(self.relationship())
            )?;
        }
        if let Some(file) = self.file_observation() {
            let prefix = if self.task.is_some() { "file " } else { "" };
            let (category, detail) = match file.actual {
                StatusActual::Available(actual) => {
                    let category = match (file.source, expected_category(actual)) {
                        (TaskObservationSource::Desired, _) => "desired_target_observation",
                        (_, Some(_)) if expected && !diff => "recorded_and_expected",
                        (_, Some(category)) => category,
                        _ => "drifted",
                    };
                    (category, observation(actual))
                }
                StatusActual::Unavailable(error) => {
                    let message = match error {
                        StatusUnavailable::InspectorInitialization => initialization_error
                            .map_or_else(
                                || "inspector initialization failed".to_owned(),
                                ToString::to_string,
                            ),
                        StatusUnavailable::Observation(error) => error.to_string(),
                    };
                    if file.source == TaskObservationSource::Desired {
                        (
                            "desired_target_observation",
                            format!("unavailable: {message}"),
                        )
                    } else {
                        ("unavailable", message)
                    }
                }
            };
            writeln!(
                out,
                "  {prefix}{}: {category}: {detail}: {}",
                text_comparison(file.source),
                file.target
            )?;
        }
        for task in &self.task_observations {
            let (category, detail) = match (task.source, task.actual) {
                (TaskObservationSource::Desired, TaskActual::Satisfied) => {
                    ("desired_target_observation", "satisfied".into())
                }
                (TaskObservationSource::Desired, TaskActual::Unsatisfied) => {
                    ("desired_target_observation", "unsatisfied".into())
                }
                (TaskObservationSource::Old, TaskActual::Satisfied) if expected && !diff => {
                    ("recorded_and_expected", "satisfied".into())
                }
                (TaskObservationSource::Old, TaskActual::Satisfied) => {
                    ("observed", "satisfied".into())
                }
                (TaskObservationSource::Old, TaskActual::Unsatisfied) => {
                    ("drifted", "unsatisfied".into())
                }
                (_, TaskActual::Unobserved) => ("unavailable", "unobserved".into()),
                (_, TaskActual::InspectionError(reason)) => {
                    ("unavailable", format!("inspection_error: {reason:?}"))
                }
            };
            writeln!(
                out,
                "  task {}: {category}: {detail}, exit: {:?}, stdout truncated: {}, stderr truncated: {}",
                text_comparison(task.source),
                task.exit_code,
                task.stdout_truncated,
                task.stderr_truncated
            )?;
        }
        Ok(())
    }
}

fn text_comparison(source: TaskObservationSource) -> &'static str {
    match source {
        TaskObservationSource::Desired => "desired-to-actual",
        TaskObservationSource::Old => "known-to-actual",
    }
}
