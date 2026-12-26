//! Immutable executor-ready action plans derived by the pure planner.

use std::collections::BTreeMap;
use std::fmt;

use crate::domain::desired::ResolvedResource;
use crate::domain::diagnostic::Diagnostic;
use crate::domain::directory_copy::{DirectoryCopyAction, KnownDirectoryCopy};
use crate::domain::directory_link::ResolvedDirectoryLink;
use crate::domain::file_copy::ResolvedFileCopy;
use crate::domain::file_link::{LinkTarget, ResolvedFileLink};
use crate::domain::ids::FullyQualifiedResourceId;
use crate::domain::known::{
    KnownDirectoryLink, KnownFileCopy, KnownFileLink, KnownResource, StaleTopologySnapshot,
    TopologyAuthority, TopologyDelta,
};
use crate::domain::paths::ResolvedPath;
use crate::domain::task::{KnownTask, ResolvedTask, TaskActual};

/// The file-link action chosen by the planner.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ActionKind {
    CreateLink,
    ReplaceLink,
    RelocateLink,
    ReplaceOwnership,
    RemoveLink,
    ForgetMissing,
    CreateCopy,
    ReplaceCopy,
    RelocateCopy,
    RemoveCopy,
    ReplaceEffect,
    CreateDirectoryLink,
    ReplaceDirectoryLink,
    RelocateDirectoryLink,
    RemoveDirectoryLink,
    CreateDirectoryCopy,
    ReplaceDirectoryCopy,
    RemoveDirectoryCopy,
    RunTask,
    RemoveTask,
    ReleaseTask,
    UpdateTask,
    Noop,
}

/// The closed semantic role assigned before action-graph construction.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ActionRole {
    CurrentCreate,
    CurrentChange,
    CurrentHandoff,
    StaleRemove,
    ForgetMissing,
}

/// One immutable graph node. The action ID is the canonical resource ID in v0.8.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct GraphAction {
    pub(crate) id: String,
    pub(crate) resource_id: FullyQualifiedResourceId,
    pub(crate) role: ActionRole,
    pub(crate) topology_authority: TopologyAuthority,
    pub(crate) topology_delta: TopologyDelta,
}

/// A direct dependency relation retained without stage-edge expansion.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct GraphDirectEdge {
    pub(crate) from: String,
    pub(crate) to: String,
    pub(crate) origin: &'static str,
}

/// A compact stage relation with action memberships and canonical stage provenance.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct GraphBarrier {
    pub(crate) id: String,
    pub(crate) after: Vec<String>,
    pub(crate) input: Vec<String>,
    pub(crate) output: Vec<String>,
    pub(crate) provenance: Vec<String>,
}

/// The planner's complete compact execution graph, independent of source order.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct PlannedActionGraph {
    pub(crate) actions: Vec<GraphAction>,
    pub(crate) direct_edges: Vec<GraphDirectEdge>,
    pub(crate) barriers: Vec<GraphBarrier>,
    pub(crate) schedule: Vec<String>,
    /// The exact committed topology from which stale ordering and projection were selected.
    pub(crate) stale_topology_snapshot: StaleTopologySnapshot,
}

/// The closed file-copy action vocabulary reserved for the copy planner and executor slice.
///
/// These values are intentionally separate from `PlannedAction` until M3 can provide every required precondition, temporary, recovery, and executor implementation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum PlannedFileCopyAction {
    Create {
        desired: ResolvedFileCopy,
    },
    Replace {
        desired: ResolvedFileCopy,
        previous: crate::domain::known::KnownFileCopy,
    },
    Relocate {
        desired: ResolvedFileCopy,
        previous: crate::domain::known::KnownFileCopy,
    },
    Remove {
        previous: crate::domain::known::KnownFileCopy,
    },
    ForgetMissing {
        previous: crate::domain::known::KnownFileCopy,
    },
    Noop {
        desired: ResolvedFileCopy,
        previous: crate::domain::known::KnownFileCopy,
    },
}

impl PlannedFileCopyAction {
    /// Returns the closed action kind represented by this copy payload.
    pub(crate) fn kind(&self) -> ActionKind {
        match self {
            Self::Create { .. } => ActionKind::CreateCopy,
            Self::Replace { .. } => ActionKind::ReplaceCopy,
            Self::Relocate { .. } => ActionKind::RelocateCopy,
            Self::Remove { .. } => ActionKind::RemoveCopy,
            Self::ForgetMissing { .. } => ActionKind::ForgetMissing,
            Self::Noop { .. } => ActionKind::Noop,
        }
    }

    /// Returns the transition-table reason attached to this copy action.
    pub(crate) fn reason(&self) -> ActionReason {
        match self {
            Self::Create { .. } => ActionReason::TargetMissing,
            Self::Replace { .. } => ActionReason::SourceChanged,
            Self::Relocate { .. } => ActionReason::TargetChanged,
            Self::Remove { .. } => ActionReason::StaleResource,
            Self::ForgetMissing { .. } => ActionReason::StaleResourceTargetMissing,
            Self::Noop { .. } => ActionReason::AlreadySatisfied,
        }
    }

    /// Returns the stable resource identity that participates in deterministic ordering.
    pub(crate) fn resource_id(&self) -> &FullyQualifiedResourceId {
        match self {
            Self::Create { desired }
            | Self::Replace { desired, .. }
            | Self::Relocate { desired, .. }
            | Self::Noop { desired, .. } => desired.resource_id(),
            Self::Remove { previous } | Self::ForgetMissing { previous } => previous.resource_id(),
        }
    }

    /// Returns the desired copy definition for actions that materialize a final copy.
    pub(crate) fn desired(&self) -> Option<&ResolvedFileCopy> {
        match self {
            Self::Create { desired }
            | Self::Replace { desired, .. }
            | Self::Relocate { desired, .. }
            | Self::Noop { desired, .. } => Some(desired),
            Self::Remove { .. } | Self::ForgetMissing { .. } => None,
        }
    }

    /// Returns the prior owned copy fact for actions that require one.
    pub(crate) fn previous(&self) -> Option<&KnownFileCopy> {
        match self {
            Self::Replace { previous, .. }
            | Self::Relocate { previous, .. }
            | Self::Remove { previous }
            | Self::ForgetMissing { previous }
            | Self::Noop { previous, .. } => Some(previous),
            Self::Create { .. } => None,
        }
    }

    /// Returns the exact no-follow predicates the executor must recheck before mutation.
    pub(crate) fn preconditions(&self) -> Vec<TargetCondition> {
        match self {
            Self::Create { desired } => vec![missing(desired.target_path())],
            Self::Replace { previous, .. } | Self::Remove { previous } => {
                vec![expected_copy(previous)]
            }
            Self::Relocate { desired, previous } => {
                vec![expected_copy(previous), missing(desired.target_path())]
            }
            Self::ForgetMissing { previous } => vec![missing(previous.target_path())],
            Self::Noop { previous, .. } => vec![expected_copy(previous)],
        }
    }

    /// Returns the exact predicates required before Known state can be changed.
    pub(crate) fn postconditions(&self) -> Vec<TargetCondition> {
        match self {
            Self::Create { desired }
            | Self::Replace { desired, .. }
            | Self::Noop { desired, .. } => vec![expected_desired_copy(desired)],
            Self::Relocate { desired, previous } => {
                vec![
                    missing(previous.target_path()),
                    expected_desired_copy(desired),
                ]
            }
            Self::Remove { previous } | Self::ForgetMissing { previous } => {
                vec![missing(previous.target_path())]
            }
        }
    }

    /// Returns the typed state transition that becomes eligible after the postcondition.
    pub(crate) fn known_state_update(&self) -> Option<KnownStateUpdate> {
        match self {
            Self::Create { desired }
            | Self::Replace { desired, .. }
            | Self::Relocate { desired, .. } => Some(KnownStateUpdate::UpsertCopy {
                resource: KnownFileCopy::from_resolved(desired),
            }),
            Self::Remove { previous } | Self::ForgetMissing { previous } => {
                Some(KnownStateUpdate::Remove {
                    resource_id: previous.resource_id().clone(),
                })
            }
            Self::Noop { .. } => None,
        }
    }

    pub(crate) fn touched_targets(&self) -> Vec<&ResolvedPath> {
        match self {
            Self::Create { desired }
            | Self::Replace { desired, .. }
            | Self::Noop { desired, .. } => vec![desired.target_path()],
            Self::Relocate { desired, previous } => {
                vec![previous.target_path(), desired.target_path()]
            }
            Self::Remove { previous } | Self::ForgetMissing { previous } => {
                vec![previous.target_path()]
            }
        }
    }
}

/// The planner reason attached to a selected action.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ActionReason {
    TargetMissing,
    SourceChanged,
    TargetChanged,
    ManagedIdentityHandoff,
    StaleResource,
    StaleResourceTargetMissing,
    AlreadySatisfied,
    TaskUnsatisfied,
    TaskRelease,
}

/// One resolved target predicate required before or after an action.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum TargetCondition {
    Missing {
        target_path: ResolvedPath,
    },
    ExpectedLink {
        target_path: ResolvedPath,
        link_target: LinkTarget,
    },
    ExpectedCopy {
        target_path: ResolvedPath,
        content_fingerprint: crate::domain::file_copy::ContentFingerprint,
    },
    ExpectedDirectoryLink {
        target_path: ResolvedPath,
        link_target: LinkTarget,
    },
}

impl TargetCondition {
    /// The target path governed by this condition.
    pub(crate) fn target_path(&self) -> &ResolvedPath {
        match self {
            Self::Missing { target_path }
            | Self::ExpectedLink { target_path, .. }
            | Self::ExpectedCopy { target_path, .. } => target_path,
            Self::ExpectedDirectoryLink { target_path, .. } => target_path,
        }
    }
}

/// The exact Known-state transition that becomes eligible after verification.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum KnownStateUpdate {
    Upsert {
        resource: KnownFileLink,
    },
    UpsertCopy {
        resource: KnownFileCopy,
    },
    Remove {
        resource_id: FullyQualifiedResourceId,
    },
    ReplaceIdentity {
        old_resource_id: FullyQualifiedResourceId,
        new_resource: KnownFileLink,
    },
}

/// The closed Known-state transition selected for any resource action.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum ResourceKnownStateUpdate {
    Upsert {
        resource: KnownResource,
    },
    Remove {
        resource_id: FullyQualifiedResourceId,
    },
    ReplaceIdentity {
        old_resource_id: FullyQualifiedResourceId,
        new_resource: KnownResource,
    },
}

impl From<KnownStateUpdate> for ResourceKnownStateUpdate {
    fn from(update: KnownStateUpdate) -> Self {
        match update {
            KnownStateUpdate::Upsert { resource } => Self::Upsert {
                resource: resource.into(),
            },
            KnownStateUpdate::UpsertCopy { resource } => Self::Upsert {
                resource: resource.into(),
            },
            KnownStateUpdate::Remove { resource_id } => Self::Remove { resource_id },
            KnownStateUpdate::ReplaceIdentity {
                old_resource_id,
                new_resource,
            } => Self::ReplaceIdentity {
                old_resource_id,
                new_resource: new_resource.into(),
            },
        }
    }
}

/// One complete action; its payload is private so every crate caller must use a validated constructor.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct PlannedAction {
    inner: PlannedActionInner,
}

/// A closed executor-plan member. The legacy link payload stays distinct while copy planning gains a typed path into the aggregate plan.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum PlannedResourceAction {
    FileLink(PlannedAction),
    FileCopy(PlannedFileCopyAction),
    DirectoryLink(PlannedDirectoryLinkAction),
    ReplaceEffect(PlannedEffectHandoff),
    Task(Box<PlannedTaskAction>),
    DirectoryCopy(Box<PlannedDirectoryCopyAction>),
}

/// A whole tree occupies one plan and graph position.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum PlannedDirectoryCopyAction {
    Mutation(DirectoryCopyAction),
    Noop(KnownDirectoryCopy),
}

impl PlannedDirectoryCopyAction {
    fn kind(&self) -> ActionKind {
        match self {
            Self::Mutation(DirectoryCopyAction::Create { .. }) => ActionKind::CreateDirectoryCopy,
            Self::Mutation(DirectoryCopyAction::Replace { .. }) => ActionKind::ReplaceDirectoryCopy,
            Self::Mutation(DirectoryCopyAction::Remove(_)) => ActionKind::RemoveDirectoryCopy,
            Self::Mutation(DirectoryCopyAction::ForgetMissing(_)) => ActionKind::ForgetMissing,
            Self::Noop(_) => ActionKind::Noop,
        }
    }

    fn effect(&self) -> &KnownDirectoryCopy {
        match self {
            Self::Mutation(
                DirectoryCopyAction::Create { final_effect, .. }
                | DirectoryCopyAction::Replace { final_effect, .. },
            ) => final_effect,
            Self::Mutation(
                DirectoryCopyAction::Remove(old) | DirectoryCopyAction::ForgetMissing(old),
            )
            | Self::Noop(old) => old,
        }
    }

    fn reason(&self) -> ActionReason {
        match self {
            Self::Mutation(DirectoryCopyAction::Create { .. }) => ActionReason::TargetMissing,
            Self::Mutation(DirectoryCopyAction::Replace { .. }) => ActionReason::SourceChanged,
            Self::Mutation(DirectoryCopyAction::Remove(_)) => ActionReason::StaleResource,
            Self::Mutation(DirectoryCopyAction::ForgetMissing(_)) => {
                ActionReason::StaleResourceTargetMissing
            }
            Self::Noop(_) => ActionReason::AlreadySatisfied,
        }
    }
}

/// A task action selected from prevalidated Desired, Known, and typed Actual facts.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum PlannedTaskAction {
    Run {
        desired: ResolvedTask,
        previous: Option<KnownTask>,
        precondition: TaskActual,
    },
    Remove {
        previous: KnownTask,
        precondition: TaskActual,
    },
    Release {
        previous: KnownTask,
        precondition: TaskActual,
    },
    Noop {
        desired: ResolvedTask,
        previous: KnownTask,
    },
}

impl PlannedTaskAction {
    pub(crate) fn kind(&self) -> ActionKind {
        match self {
            Self::Run { .. } => ActionKind::RunTask,
            Self::Remove { .. } => ActionKind::RemoveTask,
            Self::Release { .. } => ActionKind::ReleaseTask,
            Self::Noop { .. } => ActionKind::Noop,
        }
    }

    pub(crate) fn resource_id(&self) -> &FullyQualifiedResourceId {
        match self {
            Self::Run { desired, .. } | Self::Noop { desired, .. } => desired.resource_id(),
            Self::Remove { previous, .. } | Self::Release { previous, .. } => &previous.resource_id,
        }
    }
}

/// A complete executor-ready DirectoryLink action.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum PlannedDirectoryLinkAction {
    Create {
        desired: ResolvedDirectoryLink,
        superseded: Option<KnownDirectoryLink>,
    },
    Replace {
        desired: ResolvedDirectoryLink,
        previous: KnownDirectoryLink,
    },
    Relocate {
        desired: ResolvedDirectoryLink,
        previous: KnownDirectoryLink,
    },
    Remove {
        previous: KnownDirectoryLink,
    },
    ForgetMissing {
        previous: KnownDirectoryLink,
    },
    Noop {
        desired: ResolvedDirectoryLink,
        previous: KnownDirectoryLink,
    },
    ReplaceOwnership {
        desired: ResolvedDirectoryLink,
        previous: KnownDirectoryLink,
    },
}

impl PlannedDirectoryLinkAction {
    pub(crate) fn kind(&self) -> ActionKind {
        match self {
            Self::Create { .. } => ActionKind::CreateDirectoryLink,
            Self::Replace { .. } => ActionKind::ReplaceDirectoryLink,
            Self::Relocate { .. } => ActionKind::RelocateDirectoryLink,
            Self::Remove { .. } => ActionKind::RemoveDirectoryLink,
            Self::ForgetMissing { .. } => ActionKind::ForgetMissing,
            Self::Noop { .. } => ActionKind::Noop,
            Self::ReplaceOwnership { .. } => ActionKind::ReplaceOwnership,
        }
    }
    pub(crate) fn resource_id(&self) -> &FullyQualifiedResourceId {
        match self {
            Self::Create { desired, .. }
            | Self::Replace { desired, .. }
            | Self::Relocate { desired, .. }
            | Self::Noop { desired, .. }
            | Self::ReplaceOwnership { desired, .. } => desired.resource_id(),
            Self::Remove { previous } | Self::ForgetMissing { previous } => previous.resource_id(),
        }
    }
    pub(crate) fn reason(&self) -> ActionReason {
        match self {
            Self::Create { .. } => ActionReason::TargetMissing,
            Self::Replace { .. } => ActionReason::SourceChanged,
            Self::Relocate { .. } => ActionReason::TargetChanged,
            Self::Remove { .. } => ActionReason::StaleResource,
            Self::ForgetMissing { .. } => ActionReason::StaleResourceTargetMissing,
            Self::Noop { .. } => ActionReason::AlreadySatisfied,
            Self::ReplaceOwnership { .. } => ActionReason::ManagedIdentityHandoff,
        }
    }
    pub(crate) fn desired(&self) -> Option<&ResolvedDirectoryLink> {
        match self {
            Self::Create { desired, .. }
            | Self::Replace { desired, .. }
            | Self::Relocate { desired, .. }
            | Self::Noop { desired, .. }
            | Self::ReplaceOwnership { desired, .. } => Some(desired),
            _ => None,
        }
    }
    pub(crate) fn previous(&self) -> Option<&KnownDirectoryLink> {
        match self {
            Self::Replace { previous, .. }
            | Self::Relocate { previous, .. }
            | Self::Remove { previous }
            | Self::ForgetMissing { previous }
            | Self::Noop { previous, .. }
            | Self::ReplaceOwnership { previous, .. } => Some(previous),
            _ => None,
        }
    }
    pub(crate) fn preconditions(&self) -> Vec<TargetCondition> {
        match self {
            Self::Create { desired, .. } => vec![missing(desired.target_path())],
            Self::Replace { previous, .. }
            | Self::Remove { previous }
            | Self::Noop { previous, .. }
            | Self::ReplaceOwnership { previous, .. } => vec![expected_directory(previous)],
            Self::Relocate { desired, previous } => {
                vec![expected_directory(previous), missing(desired.target_path())]
            }
            Self::ForgetMissing { previous } => vec![missing(previous.target_path())],
        }
    }
    pub(crate) fn postconditions(&self) -> Vec<TargetCondition> {
        match self {
            Self::Create { desired, .. }
            | Self::Replace { desired, .. }
            | Self::Noop { desired, .. }
            | Self::ReplaceOwnership { desired, .. } => vec![expected_desired_directory(desired)],
            Self::Relocate { desired, previous } => vec![
                missing(previous.target_path()),
                expected_desired_directory(desired),
            ],
            Self::Remove { previous } | Self::ForgetMissing { previous } => {
                vec![missing(previous.target_path())]
            }
        }
    }
    pub(crate) fn known_state_update(&self) -> Option<ResourceKnownStateUpdate> {
        match self {
            Self::Create {
                desired,
                superseded: Some(old),
            } => Some(ResourceKnownStateUpdate::ReplaceIdentity {
                old_resource_id: old.resource_id().clone(),
                new_resource: KnownDirectoryLink::from_resolved(desired).into(),
            }),
            Self::Create { desired, .. }
            | Self::Replace { desired, .. }
            | Self::Relocate { desired, .. } => Some(ResourceKnownStateUpdate::Upsert {
                resource: KnownDirectoryLink::from_resolved(desired).into(),
            }),
            Self::ReplaceOwnership { desired, previous } => {
                Some(ResourceKnownStateUpdate::ReplaceIdentity {
                    old_resource_id: previous.resource_id().clone(),
                    new_resource: KnownDirectoryLink::from_resolved(desired).into(),
                })
            }
            Self::Remove { previous } | Self::ForgetMissing { previous } => {
                Some(ResourceKnownStateUpdate::Remove {
                    resource_id: previous.resource_id().clone(),
                })
            }
            Self::Noop { .. } => None,
        }
    }
    pub(crate) fn touched_targets(&self) -> Vec<&ResolvedPath> {
        match self {
            Self::Relocate { desired, previous } => {
                vec![previous.target_path(), desired.target_path()]
            }
            Self::Create { desired, .. }
            | Self::Replace { desired, .. }
            | Self::Noop { desired, .. }
            | Self::ReplaceOwnership { desired, .. } => vec![desired.target_path()],
            Self::Remove { previous } | Self::ForgetMissing { previous } => {
                vec![previous.target_path()]
            }
        }
    }
    pub(crate) fn replaced_resource_id(&self) -> Option<&FullyQualifiedResourceId> {
        match self {
            Self::Create {
                superseded: Some(old),
                ..
            } => Some(old.resource_id()),
            Self::ReplaceOwnership { previous, .. } => Some(previous.resource_id()),
            _ => None,
        }
    }
}

/// A managed same-target handoff between the two closed file effects.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct PlannedEffectHandoff {
    old_effect: KnownResource,
    final_effect: ResolvedResource,
}

impl PlannedEffectHandoff {
    pub(crate) fn new(
        old_effect: KnownResource,
        final_effect: ResolvedResource,
    ) -> Result<Self, PlannedActionError> {
        if Some(old_effect.target_path()) != final_effect.target_path() {
            return Err(PlannedActionError::TargetPathMismatch);
        }
        if old_effect.resource_id() != final_effect.resource_id() {
            return Err(PlannedActionError::ResourceIdMismatch);
        }
        Ok(Self {
            old_effect,
            final_effect,
        })
    }
    pub(crate) fn resource_id(&self) -> &FullyQualifiedResourceId {
        self.final_effect.resource_id()
    }
    /// Returns the transition-table reason attached to this effect handoff.
    pub(crate) fn reason(&self) -> ActionReason {
        ActionReason::ManagedIdentityHandoff
    }
    /// Returns the complete old owned effect required by the executor precondition.
    pub(crate) fn old_effect(&self) -> &KnownResource {
        &self.old_effect
    }
    /// Returns the exact final resolved effect required by the executor postcondition.
    pub(crate) fn final_effect(&self) -> &ResolvedResource {
        &self.final_effect
    }
    pub(crate) fn touched_targets(&self) -> Vec<&ResolvedPath> {
        vec![
            self.final_effect
                .target_path()
                .expect("file handoff has a target"),
        ]
    }

    /// Returns the exact old managed effect required before the handoff can start.
    pub(crate) fn preconditions(&self) -> Vec<TargetCondition> {
        vec![condition_for_known_effect(&self.old_effect)]
    }

    /// Returns the exact final effect that must be verified before Known state changes.
    pub(crate) fn postconditions(&self) -> Vec<TargetCondition> {
        vec![condition_for_resolved_effect(&self.final_effect)]
    }

    /// Returns the final effect that replaces the old Known fact after verification.
    pub(crate) fn known_state_update(&self) -> ResourceKnownStateUpdate {
        ResourceKnownStateUpdate::Upsert {
            resource: known_from_resolved_effect(&self.final_effect),
        }
    }
}

impl PlannedResourceAction {
    /// Maps this concrete lifecycle action to the one closed graph role.
    pub(crate) fn action_role(&self) -> Option<ActionRole> {
        Some(match self.kind() {
            ActionKind::CreateLink
            | ActionKind::CreateCopy
            | ActionKind::CreateDirectoryLink
            | ActionKind::CreateDirectoryCopy => ActionRole::CurrentCreate,
            ActionKind::RunTask => {
                if matches!(self, Self::Task(action) if matches!(action.as_ref(), PlannedTaskAction::Run { previous: None, .. }))
                {
                    ActionRole::CurrentCreate
                } else {
                    ActionRole::CurrentChange
                }
            }
            ActionKind::ReplaceLink
            | ActionKind::RelocateLink
            | ActionKind::ReplaceCopy
            | ActionKind::RelocateCopy
            | ActionKind::ReplaceDirectoryLink
            | ActionKind::RelocateDirectoryLink
            | ActionKind::ReplaceDirectoryCopy => ActionRole::CurrentChange,
            ActionKind::UpdateTask => unreachable!("update actions have a separate planner"),
            ActionKind::ReplaceOwnership | ActionKind::ReplaceEffect => ActionRole::CurrentHandoff,
            ActionKind::RemoveLink
            | ActionKind::RemoveCopy
            | ActionKind::RemoveDirectoryLink
            | ActionKind::RemoveDirectoryCopy
            | ActionKind::RemoveTask
            | ActionKind::ReleaseTask => ActionRole::StaleRemove,
            ActionKind::ForgetMissing => ActionRole::ForgetMissing,
            ActionKind::Noop => return None,
        })
    }

    pub(crate) fn kind(&self) -> ActionKind {
        match self {
            Self::FileLink(action) => action.kind(),
            Self::FileCopy(action) => action.kind(),
            Self::DirectoryLink(action) => action.kind(),
            Self::ReplaceEffect(_) => ActionKind::ReplaceEffect,
            Self::Task(action) => action.kind(),
            Self::DirectoryCopy(action) => action.kind(),
        }
    }

    pub(crate) fn resource_id(&self) -> &FullyQualifiedResourceId {
        match self {
            Self::FileLink(action) => action.resource_id(),
            Self::FileCopy(action) => action.resource_id(),
            Self::DirectoryLink(action) => action.resource_id(),
            Self::ReplaceEffect(action) => action.resource_id(),
            Self::Task(action) => action.resource_id(),
            Self::DirectoryCopy(action) => &action.effect().resource_id,
        }
    }

    /// Returns the transition-table reason attached to this selected action.
    pub(crate) fn reason(&self) -> ActionReason {
        match self {
            Self::FileLink(action) => action.reason(),
            Self::FileCopy(action) => action.reason(),
            Self::DirectoryLink(action) => action.reason(),
            Self::ReplaceEffect(action) => action.reason(),
            Self::DirectoryCopy(action) => action.reason(),
            Self::Task(action) => match action.as_ref() {
                PlannedTaskAction::Run { .. } => ActionReason::TaskUnsatisfied,
                PlannedTaskAction::Remove { .. } => ActionReason::StaleResource,
                PlannedTaskAction::Release { .. } => ActionReason::TaskRelease,
                PlannedTaskAction::Noop { .. } => ActionReason::AlreadySatisfied,
            },
        }
    }

    pub(crate) fn touched_targets(&self) -> Vec<&ResolvedPath> {
        match self {
            Self::FileLink(action) => action.touched_targets(),
            Self::FileCopy(action) => action.touched_targets(),
            Self::DirectoryLink(action) => action.touched_targets(),
            Self::ReplaceEffect(action) => action.touched_targets(),
            Self::DirectoryCopy(action) => vec![&action.effect().definition.target_path],
            Self::Task(_) => Vec::new(),
        }
    }

    /// Returns the exact predicates the common coordinator must recheck before execution.
    pub(crate) fn preconditions(&self) -> Vec<TargetCondition> {
        match self {
            Self::FileLink(action) => action.preconditions(),
            Self::FileCopy(action) => action.preconditions(),
            Self::DirectoryLink(action) => action.preconditions(),
            Self::ReplaceEffect(action) => action.preconditions(),
            Self::Task(_) | Self::DirectoryCopy(_) => Vec::new(),
        }
    }

    /// Returns the exact predicates required before the common coordinator commits Known state.
    pub(crate) fn postconditions(&self) -> Vec<TargetCondition> {
        match self {
            Self::FileLink(action) => action.postconditions(),
            Self::FileCopy(action) => action.postconditions(),
            Self::DirectoryLink(action) => action.postconditions(),
            Self::ReplaceEffect(action) => action.postconditions(),
            Self::Task(_) | Self::DirectoryCopy(_) => Vec::new(),
        }
    }

    /// Returns the complete Known-state transition eligible after postcondition verification.
    pub(crate) fn known_state_update(&self) -> Option<ResourceKnownStateUpdate> {
        match self {
            Self::FileLink(action) => action.known_state_update().map(Into::into),
            Self::FileCopy(action) => action.known_state_update().map(Into::into),
            Self::DirectoryLink(action) => action.known_state_update(),
            Self::ReplaceEffect(action) => Some(action.known_state_update()),
            Self::Task(_) | Self::DirectoryCopy(_) => None,
        }
    }

    /// Returns the stale identity replaced by a same-effect ownership handoff, if any.
    pub(crate) fn replaced_resource_id(&self) -> Option<&FullyQualifiedResourceId> {
        match self {
            Self::FileLink(action) => action.replaced_resource_id(),
            Self::FileCopy(_) | Self::ReplaceEffect(_) => None,
            Self::DirectoryLink(action) => action.replaced_resource_id(),
            Self::Task(_) | Self::DirectoryCopy(_) => None,
        }
    }
}

impl From<PlannedAction> for PlannedResourceAction {
    fn from(action: PlannedAction) -> Self {
        Self::FileLink(action)
    }
}

impl From<PlannedFileCopyAction> for PlannedResourceAction {
    fn from(action: PlannedFileCopyAction) -> Self {
        Self::FileCopy(action)
    }
}
impl From<PlannedDirectoryLinkAction> for PlannedResourceAction {
    fn from(action: PlannedDirectoryLinkAction) -> Self {
        Self::DirectoryLink(action)
    }
}

impl From<PlannedEffectHandoff> for PlannedResourceAction {
    fn from(action: PlannedEffectHandoff) -> Self {
        Self::ReplaceEffect(action)
    }
}

impl From<PlannedTaskAction> for PlannedResourceAction {
    fn from(action: PlannedTaskAction) -> Self {
        Self::Task(Box::new(action))
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum PlannedActionInner {
    CreateLink {
        desired: ResolvedFileLink,
    },
    ReplaceLink {
        desired: ResolvedFileLink,
        previous: KnownFileLink,
    },
    RelocateLink {
        desired: ResolvedFileLink,
        previous: KnownFileLink,
    },
    ReplaceOwnership {
        desired: ResolvedFileLink,
        previous: KnownFileLink,
    },
    RemoveLink {
        previous: KnownFileLink,
    },
    ForgetMissing {
        previous: KnownFileLink,
    },
    Noop {
        desired: ResolvedFileLink,
        previous: KnownFileLink,
    },
}

impl PlannedAction {
    /// Selects creation after a target has been observed missing.
    pub(crate) fn create_link(desired: ResolvedFileLink) -> Self {
        Self {
            inner: PlannedActionInner::CreateLink { desired },
        }
    }

    /// Selects a same-target replacement after an expected managed link was observed.
    pub(crate) fn replace_link(
        desired: ResolvedFileLink,
        previous: KnownFileLink,
    ) -> Result<Self, PlannedActionError> {
        require_same_resource_id(&desired, &previous)?;
        require_same_target(&desired, &previous)?;
        if desired.link_target() == previous.link_target() {
            return Err(PlannedActionError::LinkTargetUnchanged);
        }

        Ok(Self {
            inner: PlannedActionInner::ReplaceLink { desired, previous },
        })
    }

    /// Selects relocation when one stable identity changes to another target.
    pub(crate) fn relocate_link(
        desired: ResolvedFileLink,
        previous: KnownFileLink,
    ) -> Result<Self, PlannedActionError> {
        require_same_resource_id(&desired, &previous)?;
        if desired.target_path() == previous.target_path() {
            return Err(PlannedActionError::TargetPathUnchanged);
        }

        Ok(Self {
            inner: PlannedActionInner::RelocateLink { desired, previous },
        })
    }

    /// Selects an internal handoff from one managed identity to a distinct new identity.
    pub(crate) fn replace_ownership(
        desired: ResolvedFileLink,
        previous: KnownFileLink,
    ) -> Result<Self, PlannedActionError> {
        if desired.resource_id() == previous.resource_id() {
            return Err(PlannedActionError::ResourceIdsEqual);
        }
        require_same_target(&desired, &previous)?;

        Ok(Self {
            inner: PlannedActionInner::ReplaceOwnership { desired, previous },
        })
    }

    /// Selects deletion of one stale link whose ownership was proven by Actual state.
    pub(crate) fn remove_link(previous: KnownFileLink) -> Self {
        Self {
            inner: PlannedActionInner::RemoveLink { previous },
        }
    }

    /// Selects removal of a stale Known fact with no filesystem mutation.
    pub(crate) fn forget_missing(previous: KnownFileLink) -> Self {
        Self {
            inner: PlannedActionInner::ForgetMissing { previous },
        }
    }

    /// Records that Desired and Known definitions already converge at the target.
    pub(crate) fn noop(
        desired: ResolvedFileLink,
        previous: KnownFileLink,
    ) -> Result<Self, PlannedActionError> {
        require_same_resource_id(&desired, &previous)?;
        require_same_target(&desired, &previous)?;
        if desired.source_path() != previous.source_path()
            || desired.link_target() != previous.link_target()
        {
            return Err(PlannedActionError::DefinitionChanged);
        }

        Ok(Self {
            inner: PlannedActionInner::Noop { desired, previous },
        })
    }

    /// Returns the planner-selected kind without exposing mutable action payloads.
    pub(crate) fn kind(&self) -> ActionKind {
        match &self.inner {
            PlannedActionInner::CreateLink { .. } => ActionKind::CreateLink,
            PlannedActionInner::ReplaceLink { .. } => ActionKind::ReplaceLink,
            PlannedActionInner::RelocateLink { .. } => ActionKind::RelocateLink,
            PlannedActionInner::ReplaceOwnership { .. } => ActionKind::ReplaceOwnership,
            PlannedActionInner::RemoveLink { .. } => ActionKind::RemoveLink,
            PlannedActionInner::ForgetMissing { .. } => ActionKind::ForgetMissing,
            PlannedActionInner::Noop { .. } => ActionKind::Noop,
        }
    }

    /// Returns the transition-table reason implied by this action.
    pub(crate) fn reason(&self) -> ActionReason {
        match &self.inner {
            PlannedActionInner::CreateLink { .. } => ActionReason::TargetMissing,
            PlannedActionInner::ReplaceLink { .. } => ActionReason::SourceChanged,
            PlannedActionInner::RelocateLink { .. } => ActionReason::TargetChanged,
            PlannedActionInner::ReplaceOwnership { .. } => ActionReason::ManagedIdentityHandoff,
            PlannedActionInner::RemoveLink { .. } => ActionReason::StaleResource,
            PlannedActionInner::ForgetMissing { .. } => ActionReason::StaleResourceTargetMissing,
            PlannedActionInner::Noop { .. } => ActionReason::AlreadySatisfied,
        }
    }

    /// The fully qualified resource ID that provides the action's deterministic key.
    pub(crate) fn resource_id(&self) -> &FullyQualifiedResourceId {
        match &self.inner {
            PlannedActionInner::CreateLink { desired }
            | PlannedActionInner::ReplaceLink { desired, .. }
            | PlannedActionInner::RelocateLink { desired, .. }
            | PlannedActionInner::ReplaceOwnership { desired, .. }
            | PlannedActionInner::Noop { desired, .. } => desired.resource_id(),
            PlannedActionInner::RemoveLink { previous }
            | PlannedActionInner::ForgetMissing { previous } => previous.resource_id(),
        }
    }

    /// Returns the stale identity replaced by an ownership handoff, if any.
    pub(crate) fn replaced_resource_id(&self) -> Option<&FullyQualifiedResourceId> {
        match &self.inner {
            PlannedActionInner::ReplaceOwnership { previous, .. } => Some(previous.resource_id()),
            PlannedActionInner::CreateLink { .. }
            | PlannedActionInner::ReplaceLink { .. }
            | PlannedActionInner::RelocateLink { .. }
            | PlannedActionInner::RemoveLink { .. }
            | PlannedActionInner::ForgetMissing { .. }
            | PlannedActionInner::Noop { .. } => None,
        }
    }

    /// The exact no-follow predicates that must hold immediately before execution.
    pub(crate) fn preconditions(&self) -> Vec<TargetCondition> {
        match &self.inner {
            PlannedActionInner::CreateLink { desired } => vec![missing(desired.target_path())],
            PlannedActionInner::ReplaceLink { previous, .. }
            | PlannedActionInner::ReplaceOwnership { previous, .. }
            | PlannedActionInner::RemoveLink { previous } => vec![expected(previous)],
            PlannedActionInner::RelocateLink { desired, previous } => {
                vec![expected(previous), missing(desired.target_path())]
            }
            PlannedActionInner::ForgetMissing { previous } => vec![missing(previous.target_path())],
            PlannedActionInner::Noop { previous, .. } => vec![expected(previous)],
        }
    }

    /// The exact no-follow predicates that must hold before Known state may change.
    pub(crate) fn postconditions(&self) -> Vec<TargetCondition> {
        match &self.inner {
            PlannedActionInner::CreateLink { desired }
            | PlannedActionInner::ReplaceLink { desired, .. }
            | PlannedActionInner::ReplaceOwnership { desired, .. }
            | PlannedActionInner::Noop { desired, .. } => vec![expected_desired(desired)],
            PlannedActionInner::RelocateLink { desired, previous } => {
                vec![missing(previous.target_path()), expected_desired(desired)]
            }
            PlannedActionInner::RemoveLink { previous }
            | PlannedActionInner::ForgetMissing { previous } => {
                vec![missing(previous.target_path())]
            }
        }
    }

    /// The complete Known-state update eligible only after the post-condition holds.
    pub(crate) fn known_state_update(&self) -> Option<KnownStateUpdate> {
        match &self.inner {
            PlannedActionInner::CreateLink { desired }
            | PlannedActionInner::ReplaceLink { desired, .. }
            | PlannedActionInner::RelocateLink { desired, .. } => Some(KnownStateUpdate::Upsert {
                resource: KnownFileLink::from_resolved(desired),
            }),
            PlannedActionInner::ReplaceOwnership { desired, previous } => {
                Some(KnownStateUpdate::ReplaceIdentity {
                    old_resource_id: previous.resource_id().clone(),
                    new_resource: KnownFileLink::from_resolved(desired),
                })
            }
            PlannedActionInner::RemoveLink { previous }
            | PlannedActionInner::ForgetMissing { previous } => Some(KnownStateUpdate::Remove {
                resource_id: previous.resource_id().clone(),
            }),
            PlannedActionInner::Noop { .. } => None,
        }
    }

    fn touched_targets(&self) -> Vec<&ResolvedPath> {
        match &self.inner {
            PlannedActionInner::CreateLink { desired }
            | PlannedActionInner::ReplaceLink { desired, .. }
            | PlannedActionInner::ReplaceOwnership { desired, .. }
            | PlannedActionInner::Noop { desired, .. } => vec![desired.target_path()],
            PlannedActionInner::RelocateLink { desired, previous } => {
                vec![previous.target_path(), desired.target_path()]
            }
            PlannedActionInner::RemoveLink { previous }
            | PlannedActionInner::ForgetMissing { previous } => {
                vec![previous.target_path()]
            }
        }
    }
}

fn missing(target_path: &ResolvedPath) -> TargetCondition {
    TargetCondition::Missing {
        target_path: target_path.clone(),
    }
}

fn expected(known: &KnownFileLink) -> TargetCondition {
    TargetCondition::ExpectedLink {
        target_path: known.target_path().clone(),
        link_target: known.link_target().clone(),
    }
}

fn expected_desired(desired: &ResolvedFileLink) -> TargetCondition {
    TargetCondition::ExpectedLink {
        target_path: desired.target_path().clone(),
        link_target: desired.link_target().clone(),
    }
}
fn expected_directory(known: &KnownDirectoryLink) -> TargetCondition {
    TargetCondition::ExpectedDirectoryLink {
        target_path: known.target_path().clone(),
        link_target: known.link_target().clone(),
    }
}
fn expected_desired_directory(desired: &ResolvedDirectoryLink) -> TargetCondition {
    TargetCondition::ExpectedDirectoryLink {
        target_path: desired.target_path().clone(),
        link_target: desired.link_target().clone(),
    }
}

fn expected_copy(known: &KnownFileCopy) -> TargetCondition {
    TargetCondition::ExpectedCopy {
        target_path: known.target_path().clone(),
        content_fingerprint: known.content_fingerprint().clone(),
    }
}

fn expected_desired_copy(desired: &ResolvedFileCopy) -> TargetCondition {
    TargetCondition::ExpectedCopy {
        target_path: desired.target_path().clone(),
        content_fingerprint: desired.source_content_fingerprint().clone(),
    }
}

fn condition_for_known_effect(effect: &KnownResource) -> TargetCondition {
    match effect {
        KnownResource::FileLink(resource) => expected(resource),
        KnownResource::FileCopy(resource) => expected_copy(resource),
        KnownResource::DirectoryLink(resource) => expected_directory(resource),
    }
}

fn condition_for_resolved_effect(effect: &ResolvedResource) -> TargetCondition {
    match effect {
        ResolvedResource::FileLink(resource) => expected_desired(resource),
        ResolvedResource::FileCopy(resource) => expected_desired_copy(resource),
        ResolvedResource::DirectoryLink(resource) => expected_desired_directory(resource),
        ResolvedResource::Task(_) => unreachable!("task planning is not enabled"),
    }
}

fn known_from_resolved_effect(effect: &ResolvedResource) -> KnownResource {
    match effect {
        ResolvedResource::FileLink(resource) => KnownFileLink::from_resolved(resource).into(),
        ResolvedResource::FileCopy(resource) => KnownFileCopy::from_resolved(resource).into(),
        ResolvedResource::DirectoryLink(resource) => {
            KnownDirectoryLink::from_resolved(resource).into()
        }
        ResolvedResource::Task(_) => unreachable!("task execution is not enabled"),
    }
}

fn require_same_resource_id(
    desired: &ResolvedFileLink,
    previous: &KnownFileLink,
) -> Result<(), PlannedActionError> {
    if desired.resource_id() == previous.resource_id() {
        Ok(())
    } else {
        Err(PlannedActionError::ResourceIdMismatch)
    }
}

fn require_same_target(
    desired: &ResolvedFileLink,
    previous: &KnownFileLink,
) -> Result<(), PlannedActionError> {
    if desired.target_path() == previous.target_path() {
        Ok(())
    } else {
        Err(PlannedActionError::TargetPathMismatch)
    }
}

/// The reason one action payload cannot represent its selected transition.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PlannedActionError {
    ResourceIdMismatch,
    ResourceIdsEqual,
    TargetPathMismatch,
    TargetPathUnchanged,
    LinkTargetUnchanged,
    DefinitionChanged,
}

impl fmt::Display for PlannedActionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ResourceIdMismatch => formatter.write_str(
                "this action requires Desired and Known records with the same resource ID",
            ),
            Self::ResourceIdsEqual => formatter
                .write_str("replace ownership requires distinct old and new resource identities"),
            Self::TargetPathMismatch => formatter.write_str(
                "this action requires Desired and Known records with the same target path",
            ),
            Self::TargetPathUnchanged => {
                formatter.write_str("relocate link requires different old and new target paths")
            }
            Self::LinkTargetUnchanged => {
                formatter.write_str("replace link requires a changed resolved link target")
            }
            Self::DefinitionChanged => {
                formatter.write_str("noop requires equal Desired and Known file-link definitions")
            }
        }
    }
}

impl std::error::Error for PlannedActionError {}

/// An immutable plan that is executable only when it has no blocking diagnostics.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Plan {
    actions: Vec<PlannedAction>,
    resource_actions: Vec<PlannedResourceAction>,
    diagnostics: Vec<Diagnostic>,
    graph: Option<PlannedActionGraph>,
}

impl Plan {
    /// Builds a plan while rejecting multiple actions that touch the same target.
    pub(crate) fn new(
        actions: impl IntoIterator<Item = PlannedAction>,
        diagnostics: impl IntoIterator<Item = Diagnostic>,
    ) -> Result<Self, PlanError> {
        let actions = actions.into_iter().collect::<Vec<_>>();
        Self::from_resource_actions(
            actions.iter().cloned().map(PlannedResourceAction::from),
            diagnostics,
        )
    }

    /// Builds a closed mixed-effect plan. Link-only orchestration continues to use [`Self::new`] until the executor owns every copy action.
    pub(crate) fn new_with_resource_actions(
        actions: impl IntoIterator<Item = PlannedResourceAction>,
        diagnostics: impl IntoIterator<Item = Diagnostic>,
    ) -> Result<Self, PlanError> {
        Self::from_resource_actions(actions, diagnostics)
    }

    /// Builds an executable plan together with the exact pure-planner graph handoff.
    pub(crate) fn new_with_graph(
        actions: impl IntoIterator<Item = PlannedResourceAction>,
        diagnostics: impl IntoIterator<Item = Diagnostic>,
        graph: PlannedActionGraph,
    ) -> Result<Self, PlanError> {
        let mut plan = Self::from_resource_actions(actions, diagnostics)?;
        plan.graph = Some(graph);
        Ok(plan)
    }

    fn from_resource_actions(
        actions: impl IntoIterator<Item = PlannedResourceAction>,
        diagnostics: impl IntoIterator<Item = Diagnostic>,
    ) -> Result<Self, PlanError> {
        let resource_actions = actions.into_iter().collect::<Vec<_>>();
        let mut claimed_targets = BTreeMap::new();

        for action in &resource_actions {
            for target_path in action.touched_targets() {
                if let Some(first_resource_id) =
                    claimed_targets.insert(target_path.clone(), action.resource_id().clone())
                {
                    return Err(PlanError::DuplicateActionTarget {
                        target_path: target_path.clone(),
                        first_resource_id,
                        duplicate_resource_id: action.resource_id().clone(),
                    });
                }
            }
        }

        let actions = resource_actions
            .iter()
            .filter_map(|action| match action {
                PlannedResourceAction::FileLink(action) => Some(action.clone()),
                PlannedResourceAction::FileCopy(_)
                | PlannedResourceAction::DirectoryLink(_)
                | PlannedResourceAction::ReplaceEffect(_)
                | PlannedResourceAction::Task(_)
                | PlannedResourceAction::DirectoryCopy(_) => None,
            })
            .collect();

        Ok(Self {
            actions,
            resource_actions,
            diagnostics: diagnostics.into_iter().collect(),
            graph: None,
        })
    }

    /// Returns executor-ready actions without exposing mutable access.
    pub(crate) fn actions(&self) -> &[PlannedAction] {
        &self.actions
    }

    /// Returns every closed resource action, including copy actions not yet accepted by the link-only executor.
    pub(crate) fn resource_actions(&self) -> &[PlannedResourceAction] {
        &self.resource_actions
    }

    /// Returns structured diagnostics without exposing mutable access.
    pub(crate) fn diagnostics(&self) -> &[Diagnostic] {
        &self.diagnostics
    }

    /// Returns the exact compact graph selected by the planner when orchestration ran.
    pub(crate) fn graph(&self) -> Option<&PlannedActionGraph> {
        self.graph.as_ref()
    }

    /// Whether apply may execute this plan after preflight and confirmation.
    pub(crate) fn is_executable(&self) -> bool {
        self.diagnostics
            .iter()
            .all(|diagnostic| !diagnostic.is_blocking())
    }
}

/// The reason a Plan violates its executor-safety invariants.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum PlanError {
    DuplicateActionTarget {
        target_path: ResolvedPath,
        first_resource_id: FullyQualifiedResourceId,
        duplicate_resource_id: FullyQualifiedResourceId,
    },
}

impl fmt::Display for PlanError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DuplicateActionTarget {
                target_path,
                first_resource_id,
                duplicate_resource_id,
            } => write!(
                formatter,
                "plan target {target_path} is touched by both {first_resource_id} and {duplicate_resource_id}"
            ),
        }
    }
}

impl std::error::Error for PlanError {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::actual::TargetObservation;
    use crate::domain::diagnostic::Diagnostic;
    use crate::domain::file_copy::{ContentFingerprint, ResolvedFileCopy};

    fn path(name: &str) -> ResolvedPath {
        ResolvedPath::new(std::env::temp_dir().join("loadout-domain-plan").join(name)).unwrap()
    }

    fn desired(id: &str, source: &str, target: &str) -> ResolvedFileLink {
        ResolvedFileLink::new(
            FullyQualifiedResourceId::parse(id).unwrap(),
            path(source),
            path(target),
        )
        .unwrap()
    }

    fn known(id: &str, source: &str, target: &str) -> KnownFileLink {
        KnownFileLink::from_resolved(&desired(id, source, target))
    }

    fn copy(id: &str, source: &str, target: &str) -> ResolvedFileCopy {
        ResolvedFileCopy::new(
            FullyQualifiedResourceId::parse(id).unwrap(),
            path(source),
            path(target),
            ContentFingerprint::parse(
                "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            )
            .unwrap(),
        )
        .unwrap()
    }

    #[test]
    fn replace_action_carries_exact_preconditions_postconditions_and_known_update() {
        let previous = known("base/git", "store/git/config", "home/.gitconfig");
        let desired = desired("base/git", "store/git/next", "home/.gitconfig");
        let action = PlannedAction::replace_link(desired.clone(), previous.clone()).unwrap();

        assert_eq!(action.kind(), ActionKind::ReplaceLink);
        assert_eq!(action.reason(), ActionReason::SourceChanged);
        assert_eq!(
            action.preconditions(),
            [TargetCondition::ExpectedLink {
                target_path: previous.target_path().clone(),
                link_target: previous.link_target().clone(),
            }]
        );
        assert_eq!(
            action.postconditions(),
            [TargetCondition::ExpectedLink {
                target_path: desired.target_path().clone(),
                link_target: desired.link_target().clone(),
            }]
        );
        assert_eq!(
            action.known_state_update(),
            Some(KnownStateUpdate::Upsert {
                resource: KnownFileLink::from_resolved(&desired),
            })
        );
    }

    #[test]
    fn copy_actions_carry_exact_predicates_and_typed_known_updates() {
        let previous =
            KnownFileCopy::from_resolved(&copy("base/git", "store/git/config", "home/.gitconfig"));
        let desired = ResolvedFileCopy::new(
            previous.resource_id().clone(),
            path("store/git/next-config"),
            previous.target_path().clone(),
            ContentFingerprint::parse(format!("sha256:{}", "b".repeat(64))).unwrap(),
        )
        .unwrap();
        let replace = PlannedFileCopyAction::Replace {
            desired: desired.clone(),
            previous: previous.clone(),
        };

        assert_eq!(
            replace.preconditions(),
            [TargetCondition::ExpectedCopy {
                target_path: previous.target_path().clone(),
                content_fingerprint: previous.content_fingerprint().clone(),
            }]
        );
        assert_eq!(
            replace.postconditions(),
            [TargetCondition::ExpectedCopy {
                target_path: desired.target_path().clone(),
                content_fingerprint: desired.source_content_fingerprint().clone(),
            }]
        );
        assert_eq!(
            replace.known_state_update(),
            Some(KnownStateUpdate::UpsertCopy {
                resource: KnownFileCopy::from_resolved(&desired),
            })
        );

        let relocate = PlannedFileCopyAction::Relocate {
            desired: ResolvedFileCopy::new(
                desired.resource_id().clone(),
                desired.source_path().clone(),
                path("home/.config/git/config"),
                desired.source_content_fingerprint().clone(),
            )
            .unwrap(),
            previous: previous.clone(),
        };
        assert!(matches!(
            relocate.preconditions().as_slice(),
            [
                TargetCondition::ExpectedCopy { .. },
                TargetCondition::Missing { .. }
            ]
        ));
        assert!(matches!(
            PlannedFileCopyAction::Remove { previous }
                .postconditions()
                .as_slice(),
            [TargetCondition::Missing { .. }]
        ));
    }

    #[test]
    fn resource_action_exposes_handoff_predicates_and_final_known_effect() {
        let old =
            KnownFileCopy::from_resolved(&copy("base/git", "store/git/config", "home/.gitconfig"));
        let final_link = desired("base/git", "store/git/next-config", "home/.gitconfig");
        let action = PlannedResourceAction::from(
            PlannedEffectHandoff::new(old.clone().into(), final_link.clone().into()).unwrap(),
        );

        assert_eq!(
            action.preconditions(),
            [TargetCondition::ExpectedCopy {
                target_path: old.target_path().clone(),
                content_fingerprint: old.content_fingerprint().clone(),
            }]
        );
        assert_eq!(
            action.postconditions(),
            [TargetCondition::ExpectedLink {
                target_path: final_link.target_path().clone(),
                link_target: final_link.link_target().clone(),
            }]
        );
        assert_eq!(
            action.known_state_update(),
            Some(ResourceKnownStateUpdate::Upsert {
                resource: KnownFileLink::from_resolved(&final_link).into(),
            })
        );
    }

    #[test]
    fn action_constructors_reject_payloads_that_do_not_match_their_transition() {
        let previous = known("base/git", "store/git/config", "home/.gitconfig");

        assert_eq!(
            PlannedAction::replace_link(
                desired("base/git", "store/git/config", "home/.gitconfig"),
                previous.clone(),
            )
            .unwrap_err(),
            PlannedActionError::LinkTargetUnchanged
        );
        assert_eq!(
            PlannedAction::relocate_link(
                desired("base/git", "store/git/config", "home/.gitconfig"),
                previous.clone(),
            )
            .unwrap_err(),
            PlannedActionError::TargetPathUnchanged
        );
        assert_eq!(
            PlannedAction::replace_ownership(
                desired("base/git", "store/git/config", "home/.gitconfig"),
                previous,
            )
            .unwrap_err(),
            PlannedActionError::ResourceIdsEqual
        );
    }

    #[test]
    fn plan_is_blocked_by_diagnostics_and_rejects_actions_with_a_shared_target() {
        let target = path("home/.gitconfig");
        let first =
            PlannedAction::create_link(desired("base/git", "store/git/config", "home/.gitconfig"));
        let second =
            PlannedAction::create_link(desired("base/zsh", "store/zshrc", "home/.gitconfig"));

        assert!(matches!(
            Plan::new([first, second], []),
            Err(PlanError::DuplicateActionTarget { .. })
        ));

        let diagnostic = Diagnostic::UnexpectedTarget {
            resource_id: FullyQualifiedResourceId::parse("base/git").unwrap(),
            target_path: target,
            observation: TargetObservation::OtherEntry {
                kind: crate::domain::actual::OtherEntryKind::RegularFile,
            },
        };
        let blocked = Plan::new([], [diagnostic]).unwrap();

        assert!(!blocked.is_executable());
        assert!(blocked.actions().is_empty());
        assert_eq!(blocked.diagnostics().len(), 1);
    }

    #[test]
    fn aggregate_plan_retains_a_typed_copy_action_without_exposing_it_as_a_link_action() {
        let copy_action = PlannedFileCopyAction::Create {
            desired: copy("base/git", "store/git/config", "home/.gitconfig"),
        };
        let plan = Plan::new_with_resource_actions([copy_action.into()], []).unwrap();

        assert!(plan.actions().is_empty());
        assert!(plan.is_executable());
        assert!(matches!(
            plan.resource_actions(),
            [PlannedResourceAction::FileCopy(action)] if action.kind() == ActionKind::CreateCopy
        ));
    }
}
