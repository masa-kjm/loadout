use serde::Serialize;
use std::io::{self, Write};

use super::{
    Orchestration, ReportPath,
    observations::{FileResult, InspectionError, TaskObservation},
    write_report,
};
use crate::{
    application::queries::PlanReport,
    cli::{
        render::{JsonVersion, action_name},
        task_observe::ObservationSummary,
    },
    domain::{
        diagnostic::{Diagnostic, DirectoryCopyBlockReason, OrderingBlockReason, TaskBlockReason},
        directory_copy::DirectoryCopyTarget,
        ids::FullyQualifiedResourceId,
        plan::{ActionReason, PlannedResourceAction},
    },
};

#[derive(Serialize)]
struct PlanOutput<'a> {
    profile_id: &'a str,
    executable: bool,
    actions: Vec<Action<'a>>,
    phases: Vec<Phase<'a>>,
    resources: Vec<Resource<'a>>,
    diagnostics: Vec<PlanDiagnostic<'a>>,
    task_observations: Vec<TaskObservation<'a>>,
}

#[derive(Serialize)]
struct Phase<'a> {
    phase_id: &'a str,
    after: &'a [String],
}

#[derive(Serialize)]
struct Resource<'a> {
    resource_id: &'a str,
    #[serde(flatten)]
    orchestration: Orchestration<'a>,
}

#[derive(Serialize)]
struct Action<'a> {
    resource_id: &'a str,
    kind: &'static str,
    reason: &'static str,
    target_paths: Vec<ReportPath<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    replaced_resource_id: Option<&'a str>,
}

impl<'a> From<&'a PlannedResourceAction> for Action<'a> {
    fn from(action: &'a PlannedResourceAction) -> Self {
        Self {
            resource_id: action.resource_id().as_str(),
            kind: action_name(action.kind()),
            reason: match action.reason() {
                ActionReason::TargetMissing => "target_missing",
                ActionReason::SourceChanged => "source_changed",
                ActionReason::TargetChanged => "target_changed",
                ActionReason::ManagedIdentityHandoff => "managed_identity_handoff",
                ActionReason::StaleResource => "stale_resource",
                ActionReason::StaleResourceTargetMissing => "stale_resource_target_missing",
                ActionReason::AlreadySatisfied => "already_satisfied",
                ActionReason::TaskUnsatisfied => "task_unsatisfied",
                ActionReason::TaskRelease => "task_release",
            },
            target_paths: action
                .touched_targets()
                .into_iter()
                .map(|path| ReportPath::new(path.as_path()))
                .collect(),
            replaced_resource_id: action
                .replaced_resource_id()
                .map(FullyQualifiedResourceId::as_str),
        }
    }
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum PlanDiagnostic<'a> {
    TargetCollision {
        target_path: ReportPath<'a>,
        resource_ids: Vec<&'a str>,
    },
    UnexpectedTarget {
        resource_id: &'a str,
        target_path: ReportPath<'a>,
        observation: FileResult<'a>,
    },
    UnexpectedCopyTarget {
        resource_id: &'a str,
        target_path: ReportPath<'a>,
        observation: FileResult<'a>,
    },
    MissingActualObservation {
        target_path: ReportPath<'a>,
    },
    UnsupportedPlatform {
        resource_id: &'a str,
        action_kind: &'static str,
    },
    OrderingBlocked {
        resource_id: &'a str,
        reason: &'static str,
    },
    IdentityHandoffTopology {
        old_resource_id: &'a str,
        new_resource_id: &'a str,
        fact: &'a str,
    },
    UnsupportedResourceEffect {
        resource_id: &'a str,
        target_path: ReportPath<'a>,
        effect: &'static str,
    },
    IdentityHandoffPrecondition {
        old_resource_id: &'a str,
        new_resource_id: &'a str,
        target_path: ReportPath<'a>,
        observation: FileResult<'a>,
    },
    RecordedOrderConflict {
        recorded: Direction<'a>,
        proposed: Direction<'a>,
        rebuild_set: Vec<&'a str>,
        rebuild_desired: Vec<RebuildDesired<'a>>,
    },
    TaskEffectKeyCollision {
        effect_key: &'a str,
        resource_ids: Vec<&'a str>,
    },
    TaskBlocked {
        resource_id: &'a str,
        reason: &'static str,
        #[serde(skip_serializing_if = "Option::is_none")]
        inspection_error: Option<InspectionError>,
    },
}

#[derive(Serialize)]
struct Direction<'a> {
    before: &'a str,
    after: &'a str,
    sources: &'a [String],
}

#[derive(Serialize)]
struct RebuildDesired<'a> {
    recorded_resource_id: &'a str,
    desired_resource_id: &'a str,
}

fn sorted_ids(ids: &[FullyQualifiedResourceId]) -> Vec<&str> {
    let mut ids: Vec<_> = ids.iter().map(FullyQualifiedResourceId::as_str).collect();
    ids.sort_unstable();
    ids
}

impl<'a> From<&'a Diagnostic> for PlanDiagnostic<'a> {
    fn from(diagnostic: &'a Diagnostic) -> Self {
        match diagnostic {
            Diagnostic::DirectoryCopyBlocked {
                resource_id,
                target_path,
                reason,
            } => {
                let observation = match reason {
                    DirectoryCopyBlockReason::MatchingUnmanaged(fingerprint) => {
                        FileResult::MatchingUnmanagedDirectoryCopy {
                            content_fingerprint: fingerprint.as_str(),
                        }
                    }
                    DirectoryCopyBlockReason::UnexpectedTarget(actual) => match actual {
                        DirectoryCopyTarget::Missing => FileResult::Missing,
                        DirectoryCopyTarget::Complete(fingerprint) => {
                            FileResult::OtherDirectoryTree {
                                content_fingerprint: fingerprint.as_str(),
                            }
                        }
                        DirectoryCopyTarget::Unsafe { path } => FileResult::UnsafeTree {
                            failing_path: Some(ReportPath::new(path)),
                        },
                        DirectoryCopyTarget::UnsafeParent { safety, .. } => {
                            FileResult::unsafe_path(*safety)
                        }
                        DirectoryCopyTarget::NonDirectory => FileResult::OtherEntry {
                            entry_kind: "regular_file",
                        },
                        DirectoryCopyTarget::Unavailable { path } => FileResult::Unavailable {
                            reason: "observation_failed",
                            message: None,
                            failing_path: Some(ReportPath::new(path)),
                        },
                    },
                    DirectoryCopyBlockReason::PathConflict(path) => FileResult::Unavailable {
                        reason: "observation_failed",
                        message: Some(format!("Directory Copy path overlaps {}", path.display())),
                        failing_path: Some(ReportPath::new(path)),
                    },
                    DirectoryCopyBlockReason::DisjointnessUnavailable(path) => {
                        FileResult::Unavailable {
                            reason: "observation_failed",
                            message: Some(format!(
                                "cannot establish disjointness from {}",
                                path.display()
                            )),
                            failing_path: Some(ReportPath::new(path)),
                        }
                    }
                    DirectoryCopyBlockReason::EffectHandoff
                    | DirectoryCopyBlockReason::Relocation
                    | DirectoryCopyBlockReason::InvalidDefinition => {
                        return Self::UnsupportedResourceEffect {
                            resource_id: resource_id.as_str(),
                            target_path: ReportPath::new(target_path.as_path()),
                            effect: "directory_copy",
                        };
                    }
                };
                Self::UnexpectedTarget {
                    resource_id: resource_id.as_str(),
                    target_path: ReportPath::new(target_path.as_path()),
                    observation,
                }
            }
            Diagnostic::TargetCollision {
                target_path,
                resource_ids,
            } => Self::TargetCollision {
                target_path: ReportPath::new(target_path.as_path()),
                resource_ids: sorted_ids(resource_ids),
            },
            Diagnostic::UnexpectedTarget {
                resource_id,
                target_path,
                observation,
            } => Self::UnexpectedTarget {
                resource_id: resource_id.as_str(),
                target_path: ReportPath::new(target_path.as_path()),
                observation: observation.into(),
            },
            Diagnostic::UnexpectedCopyTarget {
                resource_id,
                target_path,
                observation,
            } => Self::UnexpectedCopyTarget {
                resource_id: resource_id.as_str(),
                target_path: ReportPath::new(target_path.as_path()),
                observation: observation.into(),
            },
            Diagnostic::MissingActualObservation { target_path } => {
                Self::MissingActualObservation {
                    target_path: ReportPath::new(target_path.as_path()),
                }
            }
            Diagnostic::UnsupportedPlatform {
                resource_id,
                action_kind,
            } => Self::UnsupportedPlatform {
                resource_id: resource_id.as_str(),
                action_kind: action_name(*action_kind),
            },
            Diagnostic::OrderingBlocked {
                resource_id,
                reason,
            } => Self::OrderingBlocked {
                resource_id: resource_id.as_str(),
                reason: match reason {
                    OrderingBlockReason::UnsupportedActionRoles => "unsupported_action_roles",
                    OrderingBlockReason::UnprovedPredecessor => "unproved_predecessor",
                    OrderingBlockReason::UnprovedRecordedPredecessor => {
                        "unproved_recorded_predecessor"
                    }
                    OrderingBlockReason::UnprovedTopologyPublication => {
                        "unproved_topology_publication"
                    }
                    OrderingBlockReason::Cycle => "cycle",
                },
            },
            Diagnostic::IdentityHandoffTopology {
                old_resource_id,
                new_resource_id,
                fact,
            } => Self::IdentityHandoffTopology {
                old_resource_id: old_resource_id.as_str(),
                new_resource_id: new_resource_id.as_str(),
                fact,
            },
            Diagnostic::UnsupportedResourceEffect {
                resource_id,
                target_path,
                effect,
            } => Self::UnsupportedResourceEffect {
                resource_id: resource_id.as_str(),
                target_path: ReportPath::new(target_path.as_path()),
                effect,
            },
            Diagnostic::IdentityHandoffPrecondition {
                old_resource_id,
                new_resource_id,
                target_path,
                observation,
            } => Self::IdentityHandoffPrecondition {
                old_resource_id: old_resource_id.as_str(),
                new_resource_id: new_resource_id.as_str(),
                target_path: ReportPath::new(target_path.as_path()),
                observation: observation.into(),
            },
            Diagnostic::RecordedOrderConflict {
                old_before,
                old_after,
                old_sources,
                proposed_before,
                proposed_after,
                proposed_sources,
                rebuild_set,
                rebuild_desired,
            } => Self::RecordedOrderConflict {
                recorded: Direction {
                    before: old_before.as_str(),
                    after: old_after.as_str(),
                    sources: old_sources,
                },
                proposed: Direction {
                    before: proposed_before.as_str(),
                    after: proposed_after.as_str(),
                    sources: proposed_sources,
                },
                rebuild_set: sorted_ids(rebuild_set),
                rebuild_desired: rebuild_desired
                    .iter()
                    .map(|(recorded, desired)| RebuildDesired {
                        recorded_resource_id: recorded.as_str(),
                        desired_resource_id: desired.as_str(),
                    })
                    .collect(),
            },
            Diagnostic::TaskEffectKeyCollision {
                effect_key,
                resource_ids,
            } => Self::TaskEffectKeyCollision {
                effect_key,
                resource_ids: sorted_ids(resource_ids),
            },
            Diagnostic::TaskBlocked {
                resource_id,
                reason,
            } => {
                let (reason, inspection_error) = match reason {
                    TaskBlockReason::InvalidKnownTask => ("invalid_known_task", None),
                    TaskBlockReason::MixedEffect => ("mixed_effect", None),
                    TaskBlockReason::MissingObservation => ("missing_observation", None),
                    TaskBlockReason::Unobserved => ("unobserved", None),
                    TaskBlockReason::InspectionError(error) => {
                        ("inspection_error", Some((*error).into()))
                    }
                    TaskBlockReason::ExistingEffectWithoutKnown => {
                        ("existing_effect_without_known", None)
                    }
                    TaskBlockReason::DefinitionChanged => ("definition_changed", None),
                    TaskBlockReason::StaleRemoveUnproven => ("stale_remove_unproven", None),
                };
                Self::TaskBlocked {
                    resource_id: resource_id.as_str(),
                    reason,
                    inspection_error,
                }
            }
        }
    }
}

pub(in crate::cli::render) fn render(
    out: &mut impl Write,
    report: &PlanReport,
    observations: &[ObservationSummary],
    version: JsonVersion,
) -> io::Result<()> {
    let mut task_observations: Vec<_> = observations.iter().map(TaskObservation::from).collect();
    task_observations
        .sort_unstable_by_key(|observation| (observation.resource_id, observation.comparison));
    write_report(
        out,
        version,
        PlanOutput {
            profile_id: report.profile.as_str(),
            executable: report.plan.is_executable(),
            actions: report
                .plan
                .resource_actions()
                .iter()
                .map(Action::from)
                .collect(),
            phases: report
                .phases
                .iter()
                .map(|phase| Phase {
                    phase_id: phase.id(),
                    after: phase.after(),
                })
                .collect(),
            resources: report
                .resources
                .iter()
                .map(|resource| Resource {
                    resource_id: resource.resource_id().as_str(),
                    orchestration: resource.into(),
                })
                .collect(),
            diagnostics: report
                .plan
                .diagnostics()
                .iter()
                .map(PlanDiagnostic::from)
                .collect(),
            task_observations,
        },
    )
}
