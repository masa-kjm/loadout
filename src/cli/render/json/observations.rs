use serde::Serialize;

use super::ReportPath;
use crate::{
    application::queries::directory_copy::{DirectoryCopyObservation, DirectoryCopyUnavailable},
    cli::task_observe::ObservationSummary,
    domain::{
        actual::{CopyTargetObservation, OtherEntryKind, ParentSafety, TargetObservation},
        task::{TaskActual, TaskInspectionError, TaskObservationSource},
    },
};

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(super) enum FileResult<'a> {
    Missing,
    ExpectedLink {
        link_target: ReportPath<'a>,
    },
    MatchingUnmanagedLink {
        link_target: ReportPath<'a>,
    },
    ExpectedDirectoryLink {
        link_target: ReportPath<'a>,
    },
    MatchingUnmanagedDirectoryLink {
        link_target: ReportPath<'a>,
    },
    OtherLink {
        link_target: ReportPath<'a>,
    },
    ExpectedCopy {
        content_fingerprint: &'a str,
    },
    ExpectedDirectoryCopy {
        content_fingerprint: &'a str,
    },
    MatchingUnmanagedDirectoryCopy {
        content_fingerprint: &'a str,
    },
    OtherDirectoryTree {
        content_fingerprint: &'a str,
    },
    UnsafeTree {
        #[serde(skip_serializing_if = "Option::is_none")]
        failing_path: Option<ReportPath<'a>>,
    },
    OtherRegularFile {
        content_fingerprint: &'a str,
    },
    OtherEntry {
        entry_kind: &'static str,
    },
    UnsafePath {
        parent_safety: &'static str,
    },
    Unavailable {
        reason: &'static str,
        #[serde(skip_serializing_if = "Option::is_none")]
        message: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        failing_path: Option<ReportPath<'a>>,
    },
}

impl<'a> FileResult<'a> {
    pub(super) fn directory(observation: &'a TargetObservation) -> Self {
        match observation {
            TargetObservation::ExpectedLink { link_target } => Self::ExpectedDirectoryLink {
                link_target: ReportPath::new(link_target.as_path().as_path()),
            },
            TargetObservation::MatchingUnmanagedLink { link_target } => {
                Self::MatchingUnmanagedDirectoryLink {
                    link_target: ReportPath::new(link_target.as_path().as_path()),
                }
            }
            other => other.into(),
        }
    }
}

impl FileResult<'_> {
    fn other_entry(kind: OtherEntryKind) -> Self {
        Self::OtherEntry {
            entry_kind: match kind {
                OtherEntryKind::RegularFile => "regular_file",
                OtherEntryKind::Directory => "directory",
                OtherEntryKind::Junction => "junction",
                OtherEntryKind::ReparsePoint => "reparse_point",
                OtherEntryKind::Unsupported => "unsupported",
            },
        }
    }

    pub(super) fn unsafe_path(parent: ParentSafety) -> Self {
        Self::UnsafePath {
            parent_safety: match parent {
                ParentSafety::OutsideHome => "outside_home",
                ParentSafety::Missing => "missing",
                ParentSafety::NotDirectory => "not_directory",
                ParentSafety::Symlink => "symlink",
                ParentSafety::Junction => "junction",
                ParentSafety::ReparsePoint => "reparse_point",
                ParentSafety::Safe => unreachable!("unsafe observation must have an unsafe parent"),
            },
        }
    }
}

impl<'a> From<&'a DirectoryCopyObservation> for FileResult<'a> {
    fn from(observation: &'a DirectoryCopyObservation) -> Self {
        use DirectoryCopyObservation::*;
        match observation {
            Missing => Self::Missing,
            NonDirectory => Self::other_entry(OtherEntryKind::RegularFile),
            Expected(fingerprint) => Self::ExpectedDirectoryCopy {
                content_fingerprint: fingerprint.as_str(),
            },
            MatchingUnmanaged(fingerprint) => Self::MatchingUnmanagedDirectoryCopy {
                content_fingerprint: fingerprint.as_str(),
            },
            OtherTree(fingerprint) => Self::OtherDirectoryTree {
                content_fingerprint: fingerprint.as_str(),
            },
            UnsafeTree { path } => Self::UnsafeTree {
                failing_path: Some(ReportPath::new(path)),
            },
            UnsafeParent { safety, .. } => Self::unsafe_path(*safety),
            Unavailable {
                path,
                message,
                reason,
            } => Self::Unavailable {
                reason: match reason {
                    DirectoryCopyUnavailable::InspectorInitialization => "inspector_initialization",
                    DirectoryCopyUnavailable::ObservationFailed => "observation_failed",
                },
                message: Some(message.clone()),
                failing_path: path.as_deref().map(ReportPath::new),
            },
        }
    }
}

impl<'a> From<&'a TargetObservation> for FileResult<'a> {
    fn from(value: &'a TargetObservation) -> Self {
        match value {
            TargetObservation::Missing => Self::Missing,
            TargetObservation::ExpectedLink { link_target } => Self::ExpectedLink {
                link_target: ReportPath::new(link_target.as_path().as_path()),
            },
            TargetObservation::MatchingUnmanagedLink { link_target } => {
                Self::MatchingUnmanagedLink {
                    link_target: ReportPath::new(link_target.as_path().as_path()),
                }
            }
            TargetObservation::OtherLink { link_target } => Self::OtherLink {
                link_target: ReportPath::new(link_target.as_path().as_path()),
            },
            TargetObservation::OtherEntry { kind } => Self::other_entry(*kind),
            TargetObservation::UnsafePath { parent_safety } => Self::unsafe_path(*parent_safety),
        }
    }
}

impl<'a> From<&'a CopyTargetObservation> for FileResult<'a> {
    fn from(value: &'a CopyTargetObservation) -> Self {
        match value {
            CopyTargetObservation::Missing => Self::Missing,
            CopyTargetObservation::ExpectedCopy {
                content_fingerprint,
            } => Self::ExpectedCopy {
                content_fingerprint: content_fingerprint.as_str(),
            },
            CopyTargetObservation::OtherRegularFile {
                content_fingerprint,
            } => Self::OtherRegularFile {
                content_fingerprint: content_fingerprint.as_str(),
            },
            CopyTargetObservation::OtherEntry { kind } => Self::other_entry(*kind),
            CopyTargetObservation::UnsafePath { parent_safety } => {
                Self::unsafe_path(*parent_safety)
            }
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum InspectionError {
    Conflict,
    CommandError,
    Unavailable,
    Timeout,
}

impl From<TaskInspectionError> for InspectionError {
    fn from(value: TaskInspectionError) -> Self {
        match value {
            TaskInspectionError::Conflict => Self::Conflict,
            TaskInspectionError::CommandError => Self::CommandError,
            TaskInspectionError::Unavailable => Self::Unavailable,
            TaskInspectionError::Timeout => Self::Timeout,
        }
    }
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum TaskResult {
    Satisfied,
    Unsatisfied,
    Unobserved,
    InspectionError { reason: InspectionError },
}

impl From<TaskActual> for TaskResult {
    fn from(value: TaskActual) -> Self {
        match value {
            TaskActual::Satisfied => Self::Satisfied,
            TaskActual::Unsatisfied => Self::Unsatisfied,
            TaskActual::Unobserved => Self::Unobserved,
            TaskActual::InspectionError(error) => Self::InspectionError {
                reason: error.into(),
            },
        }
    }
}

#[derive(Serialize)]
pub(super) struct TaskObservation<'a> {
    pub(super) resource_id: &'a str,
    pub(super) comparison: &'static str,
    kind: &'static str,
    result: TaskResult,
    exit_code: Option<i32>,
    stdout_truncated: bool,
    stderr_truncated: bool,
}

impl<'a> From<&'a ObservationSummary> for TaskObservation<'a> {
    fn from(summary: &'a ObservationSummary) -> Self {
        Self {
            resource_id: &summary.resource_id,
            comparison: comparison_name(summary.source),
            kind: "task",
            result: summary.actual.into(),
            exit_code: summary.exit_code,
            stdout_truncated: summary.stdout_truncated,
            stderr_truncated: summary.stderr_truncated,
        }
    }
}

pub(super) fn comparison_name(source: TaskObservationSource) -> &'static str {
    match source {
        TaskObservationSource::Desired => "desired_to_actual",
        TaskObservationSource::Old => "known_to_actual",
    }
}
