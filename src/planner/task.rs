//! Pure task transition table and exact effect-key collision proof.

use std::collections::{BTreeMap, BTreeSet};

use crate::domain::desired::{ResolvedDesired, ResolvedResource};
use crate::domain::diagnostic::{Diagnostic, TaskBlockReason};
use crate::domain::hashes::task_definition_hash;
use crate::domain::ids::FullyQualifiedResourceId;
use crate::domain::known::KnownState;
use crate::domain::plan::PlannedTaskAction;
use crate::domain::task::{
    KnownTask, TaskActual, TaskActualState, TaskObservationSource, TaskRemoval,
};
use crate::planner::PlanContribution;

pub(super) fn contribute(
    desired: &ResolvedDesired,
    known: &KnownState,
    known_tasks: &[KnownTask],
    actual: &TaskActualState,
) -> PlanContribution {
    let identity_errors = validate_task_identities(desired, known, known_tasks);
    if !identity_errors.is_empty() {
        return PlanContribution::new([], identity_errors);
    }
    let desired_tasks = desired
        .variants()
        .iter()
        .filter_map(|resource| match resource {
            ResolvedResource::Task(task) => Some((task.resource_id().clone(), task.as_ref())),
            _ => None,
        })
        .collect::<BTreeMap<_, _>>();
    let old_tasks = known_tasks
        .iter()
        .map(|task| (task.resource_id.clone(), task))
        .collect::<BTreeMap<_, _>>();
    let mut actions = Vec::new();
    let mut diagnostics = Vec::new();
    let ids = desired_tasks
        .keys()
        .chain(old_tasks.keys())
        .cloned()
        .collect::<BTreeSet<_>>();
    for id in ids {
        let desired_task = desired_tasks.get(&id).copied();
        let old = old_tasks.get(&id).copied();
        if (desired_task.is_some() && known.get_variant(&id).is_some())
            || (old.is_some()
                && desired.variants().iter().any(|resource| {
                    resource.resource_id() == &id && !matches!(resource, ResolvedResource::Task(_))
                }))
        {
            diagnostics.push(blocked(&id, TaskBlockReason::MixedEffect));
            continue;
        }
        match (desired_task, old) {
            (Some(desired_task), Some(old)) => {
                if task_definition_hash(desired_task) != old.definition_hash {
                    diagnostics.push(blocked(&id, TaskBlockReason::DefinitionChanged));
                    continue;
                }
                match observation(
                    actual,
                    &id,
                    TaskObservationSource::Desired,
                    &mut diagnostics,
                ) {
                    Some(TaskActual::Satisfied) => actions.push(
                        PlannedTaskAction::Noop {
                            desired: desired_task.clone(),
                            previous: old.clone(),
                        }
                        .into(),
                    ),
                    Some(TaskActual::Unsatisfied) => actions.push(
                        PlannedTaskAction::Run {
                            desired: desired_task.clone(),
                            previous: Some(old.clone()),
                            precondition: TaskActual::Unsatisfied,
                        }
                        .into(),
                    ),
                    _ => {}
                }
            }
            (Some(desired_task), None) => {
                match observation(
                    actual,
                    &id,
                    TaskObservationSource::Desired,
                    &mut diagnostics,
                ) {
                    Some(TaskActual::Satisfied) => {
                        diagnostics.push(blocked(&id, TaskBlockReason::ExistingEffectWithoutKnown))
                    }
                    Some(TaskActual::Unsatisfied) => actions.push(
                        PlannedTaskAction::Run {
                            desired: desired_task.clone(),
                            previous: None,
                            precondition: TaskActual::Unsatisfied,
                        }
                        .into(),
                    ),
                    _ => {}
                }
            }
            (None, Some(old)) => {
                match observation(actual, &id, TaskObservationSource::Old, &mut diagnostics) {
                    Some(TaskActual::Satisfied) => match old.removal {
                        TaskRemoval::Remove { .. } => actions.push(
                            PlannedTaskAction::Remove {
                                previous: old.clone(),
                                precondition: TaskActual::Satisfied,
                            }
                            .into(),
                        ),
                        TaskRemoval::Persistent => actions.push(
                            PlannedTaskAction::Release {
                                previous: old.clone(),
                                precondition: TaskActual::Satisfied,
                            }
                            .into(),
                        ),
                    },
                    Some(TaskActual::Unsatisfied) => match old.removal {
                        TaskRemoval::Remove { .. } => {
                            diagnostics.push(blocked(&id, TaskBlockReason::StaleRemoveUnproven))
                        }
                        TaskRemoval::Persistent => actions.push(
                            PlannedTaskAction::Release {
                                previous: old.clone(),
                                precondition: TaskActual::Unsatisfied,
                            }
                            .into(),
                        ),
                    },
                    _ => {}
                }
            }
            (None, None) => unreachable!("union contains only Desired or Known task IDs"),
        }
    }
    PlanContribution::new(actions, diagnostics)
}

/// Checks every task identity claim before any task observation is permitted.
pub(crate) fn validate_task_identities(
    desired: &ResolvedDesired,
    known: &KnownState,
    known_tasks: &[KnownTask],
) -> Vec<Diagnostic> {
    let mut seen_old = BTreeSet::new();
    let invalid = known_tasks
        .iter()
        .filter(|task| {
            !seen_old.insert(task.resource_id.clone())
                || known.get_variant(&task.resource_id).is_some()
        })
        .map(|task| task.resource_id.clone())
        .collect::<BTreeSet<_>>();
    if !invalid.is_empty() {
        return invalid
            .into_iter()
            .map(|id| blocked(&id, TaskBlockReason::InvalidKnownTask))
            .collect();
    }

    // Every declaration and every historical task claims its key, including stale effects.
    let mut claims = BTreeMap::<String, BTreeSet<FullyQualifiedResourceId>>::new();
    for resource in desired.variants() {
        if let ResolvedResource::Task(task) = resource
            && let Some(key) = task.effect_key()
        {
            claims
                .entry(key.into())
                .or_default()
                .insert(task.resource_id().clone());
        }
    }
    for task in known_tasks {
        if let Some(key) = &task.effect_key {
            claims
                .entry(key.clone())
                .or_default()
                .insert(task.resource_id.clone());
        }
    }
    claims
        .into_iter()
        .filter_map(|(effect_key, resource_ids)| {
            (resource_ids.len() > 1).then(|| Diagnostic::TaskEffectKeyCollision {
                effect_key,
                resource_ids: resource_ids.into_iter().collect(),
            })
        })
        .collect()
}

fn observation(
    actual: &TaskActualState,
    id: &FullyQualifiedResourceId,
    source: TaskObservationSource,
    diagnostics: &mut Vec<Diagnostic>,
) -> Option<TaskActual> {
    match actual.get(id, source) {
        Some(TaskActual::Satisfied) => Some(TaskActual::Satisfied),
        Some(TaskActual::Unsatisfied) => Some(TaskActual::Unsatisfied),
        Some(TaskActual::Unobserved) => {
            diagnostics.push(blocked(id, TaskBlockReason::Unobserved));
            None
        }
        Some(TaskActual::InspectionError(reason)) => {
            diagnostics.push(blocked(id, TaskBlockReason::InspectionError(reason)));
            None
        }
        None => {
            diagnostics.push(blocked(id, TaskBlockReason::MissingObservation));
            None
        }
    }
}

fn blocked(id: &FullyQualifiedResourceId, reason: TaskBlockReason) -> Diagnostic {
    Diagnostic::TaskBlocked {
        resource_id: id.clone(),
        reason,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::actual::{ActualFileLink, ActualState, TargetObservation};
    use crate::domain::desired::{
        ResolvedOrchestration, ResolvedResource, ResolvedResourceOrchestration, ResolvedStage,
    };
    use crate::domain::directory_link::ActualDirectoryLinkState;
    use crate::domain::file_link::ResolvedFileLink;
    use crate::domain::hashes::DefinitionHash;
    use crate::domain::ids::ProfileId;
    use crate::domain::known::{
        AppliedDirectEdge, AppliedLifecycleTopology, KnownFileLink, KnownState,
    };
    use crate::domain::paths::ResolvedPath;
    use crate::domain::plan::{ActionKind, ActionRole};
    use crate::domain::task::{
        ResolvedTask, TaskApply, TaskExecution, TaskProcess, TaskRun, TaskStdin,
    };

    fn id(raw: &str) -> FullyQualifiedResourceId {
        FullyQualifiedResourceId::parse(raw).unwrap()
    }

    fn path(name: &str) -> ResolvedPath {
        ResolvedPath::new(std::env::temp_dir().join(name)).unwrap()
    }

    fn execution(command: &str, observe: bool) -> TaskExecution {
        TaskExecution {
            run: TaskRun::Process(TaskProcess {
                executable: command.into(),
                arguments: Vec::new(),
            }),
            working_directory: std::env::temp_dir().to_string_lossy().into_owned(),
            inherit_env: Vec::new(),
            stdin: TaskStdin::Closed,
            timeout_seconds: observe.then_some(15),
        }
    }

    fn task(name: &str, key: Option<&str>, persistent: bool) -> ResolvedTask {
        ResolvedTask::new(
            id(name),
            key.map(str::to_owned),
            execution("/bin/check", true),
            TaskApply {
                execution: execution("/bin/apply", false),
                capture: None,
            },
            if persistent {
                TaskRemoval::Persistent
            } else {
                TaskRemoval::Remove {
                    execution: Box::new(execution("/bin/remove", false)),
                }
            },
        )
    }

    fn old(task: &ResolvedTask) -> KnownTask {
        KnownTask {
            resource_id: task.resource_id().clone(),
            definition_hash: task_definition_hash(task),
            effect_key: task.effect_key().map(str::to_owned),
            observe: task.observe().clone(),
            removal: task.removal().clone(),
        }
    }

    fn desired(resources: Vec<ResolvedResource>) -> ResolvedDesired {
        ResolvedDesired::new(ProfileId::parse("base").unwrap(), resources).unwrap()
    }

    fn observation(id: &str, source: TaskObservationSource, value: TaskActual) -> TaskActualState {
        let mut actual = TaskActualState::default();
        actual.insert(self::id(id), source, value).unwrap();
        actual
    }

    fn plan(
        desired: &ResolvedDesired,
        known: &KnownState,
        old: &[KnownTask],
        actual: &TaskActualState,
    ) -> crate::domain::plan::Plan {
        crate::planner::plan_with_tasks(
            desired,
            known,
            &ActualState::default(),
            &ActualDirectoryLinkState::default(),
            old,
            actual,
        )
    }

    fn kinds(plan: &crate::domain::plan::Plan) -> Vec<ActionKind> {
        plan.resource_actions()
            .iter()
            .map(|action| action.kind())
            .collect()
    }

    #[test]
    fn ordered_transition_rows_select_exact_actions_and_blocks() {
        let remove = task("base/remove", None, false);
        let persistent = task("base/persistent", None, true);
        let empty = desired(Vec::new());
        assert!(
            plan(
                &empty,
                &KnownState::empty(),
                &[],
                &TaskActualState::default()
            )
            .resource_actions()
            .is_empty()
        );
        for (actual, expected) in [
            (TaskActual::Unobserved, TaskBlockReason::Unobserved),
            (
                TaskActual::InspectionError(crate::domain::task::TaskInspectionError::Conflict),
                TaskBlockReason::InspectionError(
                    crate::domain::task::TaskInspectionError::Conflict,
                ),
            ),
        ] {
            let result = plan(
                &desired(vec![remove.clone().into()]),
                &KnownState::empty(),
                &[],
                &observation("base/remove", TaskObservationSource::Desired, actual),
            );
            assert_eq!(
                result.diagnostics(),
                &[blocked(remove.resource_id(), expected)]
            );
            assert!(!result.is_executable());
        }
        let absent_satisfied = plan(
            &desired(vec![remove.clone().into()]),
            &KnownState::empty(),
            &[],
            &observation(
                "base/remove",
                TaskObservationSource::Desired,
                TaskActual::Satisfied,
            ),
        );
        assert_eq!(
            absent_satisfied.diagnostics(),
            &[blocked(
                remove.resource_id(),
                TaskBlockReason::ExistingEffectWithoutKnown
            )]
        );
        let first = plan(
            &desired(vec![remove.clone().into()]),
            &KnownState::empty(),
            &[],
            &observation(
                "base/remove",
                TaskObservationSource::Desired,
                TaskActual::Unsatisfied,
            ),
        );
        assert_eq!(kinds(&first), [ActionKind::RunTask]);
        assert_eq!(
            first.graph().unwrap().actions[0].role,
            ActionRole::CurrentCreate
        );
        let known = old(&remove);
        let same_satisfied = plan(
            &desired(vec![remove.clone().into()]),
            &KnownState::empty(),
            std::slice::from_ref(&known),
            &observation(
                "base/remove",
                TaskObservationSource::Desired,
                TaskActual::Satisfied,
            ),
        );
        assert_eq!(kinds(&same_satisfied), [ActionKind::Noop]);
        let repeat = plan(
            &desired(vec![remove.clone().into()]),
            &KnownState::empty(),
            std::slice::from_ref(&known),
            &observation(
                "base/remove",
                TaskObservationSource::Desired,
                TaskActual::Unsatisfied,
            ),
        );
        assert_eq!(kinds(&repeat), [ActionKind::RunTask]);
        assert_eq!(
            repeat.graph().unwrap().actions[0].role,
            ActionRole::CurrentChange
        );
        let mut different = known.clone();
        different.definition_hash =
            DefinitionHash::parse(format!("sha256:{}", "0".repeat(64))).unwrap();
        let changed = plan(
            &desired(vec![remove.clone().into()]),
            &KnownState::empty(),
            &[different],
            &TaskActualState::default(),
        );
        assert_eq!(
            changed.diagnostics(),
            &[blocked(
                remove.resource_id(),
                TaskBlockReason::DefinitionChanged
            )]
        );
        let stale_remove = plan(
            &empty,
            &KnownState::empty(),
            std::slice::from_ref(&known),
            &observation(
                "base/remove",
                TaskObservationSource::Old,
                TaskActual::Satisfied,
            ),
        );
        assert_eq!(kinds(&stale_remove), [ActionKind::RemoveTask]);
        let stale_unsatisfied = plan(
            &empty,
            &KnownState::empty(),
            &[known],
            &observation(
                "base/remove",
                TaskObservationSource::Old,
                TaskActual::Unsatisfied,
            ),
        );
        assert_eq!(
            stale_unsatisfied.diagnostics(),
            &[blocked(
                remove.resource_id(),
                TaskBlockReason::StaleRemoveUnproven
            )]
        );
        for actual in [TaskActual::Satisfied, TaskActual::Unsatisfied] {
            let released = plan(
                &empty,
                &KnownState::empty(),
                &[old(&persistent)],
                &observation("base/persistent", TaskObservationSource::Old, actual),
            );
            assert_eq!(kinds(&released), [ActionKind::ReleaseTask]);
            assert_eq!(
                released.graph().unwrap().actions[0].role,
                ActionRole::StaleRemove
            );
        }
    }

    #[test]
    fn duplicate_actual_for_one_source_is_rejected() {
        let mut actual = TaskActualState::default();
        actual
            .insert(
                id("base/job"),
                TaskObservationSource::Desired,
                TaskActual::Satisfied,
            )
            .unwrap();
        assert!(
            actual
                .insert(
                    id("base/job"),
                    TaskObservationSource::Desired,
                    TaskActual::Unsatisfied
                )
                .is_err()
        );
    }

    #[test]
    fn duplicate_prevalidated_known_task_blocks_before_observation() {
        let task = task("base/job", None, true);
        let old = old(&task);
        let result = plan(
            &desired(vec![task.into()]),
            &KnownState::empty(),
            &[old.clone(), old],
            &TaskActualState::default(),
        );
        assert_eq!(
            result.diagnostics(),
            &[blocked(&id("base/job"), TaskBlockReason::InvalidKnownTask)]
        );
        assert!(result.resource_actions().is_empty());
    }

    #[test]
    fn same_id_file_and_task_known_is_rejected_before_stale_graph_construction() {
        let file = ResolvedFileLink::new(
            id("base/job"),
            path("loadout-invalid-known-source"),
            path("loadout-invalid-known-target"),
        )
        .unwrap();
        let known = KnownState::new([KnownFileLink::from_resolved(&file)]).unwrap();
        let task = task("base/job", None, true);
        let result = plan(
            &desired(Vec::new()),
            &known,
            &[old(&task)],
            &TaskActualState::default(),
        );
        assert!(!result.is_executable());
        assert!(
            result
                .diagnostics()
                .contains(&blocked(&id("base/job"), TaskBlockReason::InvalidKnownTask))
        );
    }

    #[test]
    fn exact_effect_keys_block_all_cross_identity_claims_before_observation() {
        let a = task("base/a", Some("shared"), true);
        let b = task("base/b", Some("shared"), false);
        let two_desired = plan(
            &desired(vec![a.clone().into(), b.clone().into()]),
            &KnownState::empty(),
            &[],
            &TaskActualState::default(),
        );
        assert_eq!(
            two_desired.diagnostics(),
            &[Diagnostic::TaskEffectKeyCollision {
                effect_key: "shared".into(),
                resource_ids: vec![id("base/a"), id("base/b")]
            }]
        );
        let two_known = plan(
            &desired(Vec::new()),
            &KnownState::empty(),
            &[old(&a), old(&b)],
            &TaskActualState::default(),
        );
        assert_eq!(two_known.diagnostics(), two_desired.diagnostics());
        let stale = plan(
            &desired(vec![b.clone().into()]),
            &KnownState::empty(),
            &[old(&a)],
            &TaskActualState::default(),
        );
        assert_eq!(stale.diagnostics(), two_desired.diagnostics());
        assert!(stale.resource_actions().is_empty());
        assert_eq!(
            validate_task_identities(
                &desired(vec![b.clone().into()]),
                &KnownState::empty(),
                &[old(&a)]
            ),
            two_desired.diagnostics()
        );
        let mut changed_key = old(&a);
        changed_key.effect_key = Some("old-key".into());
        let same_id = plan(
            &desired(vec![a.into()]),
            &KnownState::empty(),
            &[changed_key],
            &TaskActualState::default(),
        );
        assert!(
            !same_id
                .diagnostics()
                .iter()
                .any(|diagnostic| matches!(diagnostic, Diagnostic::TaskEffectKeyCollision { .. }))
        );
    }

    #[test]
    fn undeclared_keys_cannot_prove_overlap_and_release_does_not_adopt_on_readd() {
        let a = task("base/a", None, true);
        let b = task("base/b", None, true);
        let mut actual = TaskActualState::default();
        actual
            .insert(
                id("base/a"),
                TaskObservationSource::Desired,
                TaskActual::Unsatisfied,
            )
            .unwrap();
        actual
            .insert(
                id("base/b"),
                TaskObservationSource::Desired,
                TaskActual::Unsatisfied,
            )
            .unwrap();
        let concurrent = plan(
            &desired(vec![a.clone().into(), b.into()]),
            &KnownState::empty(),
            &[],
            &actual,
        );
        assert!(concurrent.is_executable());
        assert_eq!(
            kinds(&concurrent),
            [ActionKind::RunTask, ActionKind::RunTask]
        );
        let released = plan(
            &desired(Vec::new()),
            &KnownState::empty(),
            &[old(&a)],
            &observation("base/a", TaskObservationSource::Old, TaskActual::Satisfied),
        );
        assert_eq!(kinds(&released), [ActionKind::ReleaseTask]);
        let readd = plan(
            &desired(vec![a.into()]),
            &KnownState::empty(),
            &[],
            &observation(
                "base/a",
                TaskObservationSource::Desired,
                TaskActual::Satisfied,
            ),
        );
        assert_eq!(
            readd.diagnostics(),
            &[blocked(
                &id("base/a"),
                TaskBlockReason::ExistingEffectWithoutKnown
            )]
        );
    }

    #[test]
    fn distinct_task_identities_never_form_a_cross_resource_handoff() {
        let stale = task("base/stale", Some("old-key"), false);
        let current = task("base/current", Some("new-key"), true);
        let mut actual = TaskActualState::default();
        actual
            .insert(
                id("base/stale"),
                TaskObservationSource::Old,
                TaskActual::Satisfied,
            )
            .unwrap();
        actual
            .insert(
                id("base/current"),
                TaskObservationSource::Desired,
                TaskActual::Unsatisfied,
            )
            .unwrap();
        let plan = plan(
            &desired(vec![current.into()]),
            &KnownState::empty(),
            &[old(&stale)],
            &actual,
        );
        assert!(plan.is_executable());
        assert_eq!(kinds(&plan), [ActionKind::RunTask, ActionKind::RemoveTask]);
        assert!(
            plan.resource_actions()
                .iter()
                .all(|action| action.kind() != ActionKind::ReplaceEffect)
        );
    }

    #[test]
    fn mixed_file_task_graph_records_dependency_and_success_only_topology() {
        let file = ResolvedFileLink::new(
            id("base/file"),
            path("loadout-task-plan-source"),
            path("loadout-task-plan-target"),
        )
        .unwrap();
        let task = task("base/job", None, true);
        let desired = desired(vec![file.clone().into(), task.clone().into()]).with_orchestration(
            ResolvedOrchestration::new(
                vec![
                    ResolvedStage::new("stage/base/prepare".into(), Vec::new()),
                    ResolvedStage::new("stage/base/work".into(), vec!["stage/base/prepare".into()]),
                ],
                vec![
                    ResolvedResourceOrchestration::new(
                        id("base/file"),
                        Some("stage/base/prepare".into()),
                        Vec::new(),
                    ),
                    ResolvedResourceOrchestration::new(
                        id("base/job"),
                        Some("stage/base/work".into()),
                        vec![id("base/file")],
                    ),
                ],
            ),
        );
        let actual = ActualState::new([ActualFileLink::new(
            file.target_path().clone(),
            TargetObservation::Missing,
        )
        .unwrap()])
        .unwrap();
        let mut task_actual = TaskActualState::default();
        task_actual
            .insert(
                id("base/job"),
                TaskObservationSource::Desired,
                TaskActual::Unsatisfied,
            )
            .unwrap();
        let known = KnownState::empty();
        let plan = crate::planner::plan_with_tasks(
            &desired,
            &known,
            &actual,
            &ActualDirectoryLinkState::default(),
            &[],
            &task_actual,
        );
        assert!(
            plan.is_executable(),
            "{:?} {:?}",
            plan.diagnostics(),
            plan.graph()
        );
        assert_eq!(plan.graph().unwrap().schedule, ["base/file", "base/job"]);
        assert_eq!(plan.graph().unwrap().direct_edges.len(), 1);
        assert_eq!(
            plan.graph().unwrap().actions[1].role,
            ActionRole::CurrentCreate
        );
        assert!(
            !plan.graph().unwrap().actions[1]
                .topology_delta
                .add_current_direct
                .is_empty()
        );
        assert!(known.topology().current_direct().is_empty());
    }

    #[test]
    fn stale_tasks_follow_recorded_reverse_order() {
        let a = task("base/a", None, false);
        let b = task("base/b", None, false);
        let topology = AppliedLifecycleTopology::new(
            vec![AppliedDirectEdge {
                from: id("base/a"),
                to: id("base/b"),
                origin: "depends_on",
            }],
            Vec::new(),
            Vec::new(),
            Vec::new(),
        );
        let known = KnownState::empty().with_topology(topology);
        let mut actual = TaskActualState::default();
        actual
            .insert(
                id("base/a"),
                TaskObservationSource::Old,
                TaskActual::Satisfied,
            )
            .unwrap();
        actual
            .insert(
                id("base/b"),
                TaskObservationSource::Old,
                TaskActual::Satisfied,
            )
            .unwrap();
        let plan = plan(&desired(Vec::new()), &known, &[old(&a), old(&b)], &actual);
        assert!(plan.is_executable(), "{:?}", plan.diagnostics());
        assert_eq!(plan.graph().unwrap().schedule, ["base/b", "base/a"]);
        assert_eq!(
            kinds(&plan),
            [ActionKind::RemoveTask, ActionKind::RemoveTask]
        );
    }

    #[test]
    fn stale_file_and_task_follow_recorded_reverse_order() {
        let file = ResolvedFileLink::new(
            id("base/file"),
            path("loadout-stale-mixed-source"),
            path("loadout-stale-mixed-target"),
        )
        .unwrap();
        let task = task("base/task", None, false);
        let topology = AppliedLifecycleTopology::new(
            vec![AppliedDirectEdge {
                from: id("base/file"),
                to: id("base/task"),
                origin: "depends_on",
            }],
            Vec::new(),
            Vec::new(),
            Vec::new(),
        );
        let known = KnownState::new([KnownFileLink::from_resolved(&file)])
            .unwrap()
            .with_topology(topology);
        let actual = ActualState::new([ActualFileLink::new(
            file.target_path().clone(),
            TargetObservation::ExpectedLink {
                link_target: file.link_target().clone(),
            },
        )
        .unwrap()])
        .unwrap();
        let task_actual = observation(
            "base/task",
            TaskObservationSource::Old,
            TaskActual::Satisfied,
        );
        let plan = crate::planner::plan_with_tasks(
            &desired(Vec::new()),
            &known,
            &actual,
            &ActualDirectoryLinkState::default(),
            &[old(&task)],
            &task_actual,
        );
        assert!(plan.is_executable(), "{:?}", plan.diagnostics());
        assert_eq!(plan.graph().unwrap().schedule, ["base/task", "base/file"]);
        assert_eq!(
            kinds(&plan),
            [ActionKind::RemoveTask, ActionKind::RemoveLink]
        );
    }

    #[test]
    fn unchanged_known_task_proves_a_file_actions_direct_prerequisite() {
        let task = task("base/prerequisite", None, true);
        let file = ResolvedFileLink::new(
            id("base/output"),
            path("loadout-task-prerequisite-source"),
            path("loadout-task-prerequisite-target"),
        )
        .unwrap();
        let desired = desired(vec![task.clone().into(), file.clone().into()]).with_orchestration(
            ResolvedOrchestration::new(
                Vec::new(),
                vec![
                    ResolvedResourceOrchestration::new(id("base/prerequisite"), None, Vec::new()),
                    ResolvedResourceOrchestration::new(
                        id("base/output"),
                        None,
                        vec![id("base/prerequisite")],
                    ),
                ],
            ),
        );
        let file_actual = ActualState::new([ActualFileLink::new(
            file.target_path().clone(),
            TargetObservation::Missing,
        )
        .unwrap()])
        .unwrap();
        let task_actual = observation(
            "base/prerequisite",
            TaskObservationSource::Desired,
            TaskActual::Satisfied,
        );
        let plan = crate::planner::plan_with_tasks(
            &desired,
            &KnownState::empty(),
            &file_actual,
            &ActualDirectoryLinkState::default(),
            &[old(&task)],
            &task_actual,
        );
        assert!(plan.is_executable(), "{:?}", plan.diagnostics());
        let graph = plan.graph().unwrap();
        assert_eq!(graph.schedule, ["base/output"]);
        assert_eq!(
            graph.actions[0].topology_delta.add_current_direct[0].from,
            id("base/prerequisite")
        );
    }

    #[test]
    fn unchanged_task_known_ids_detect_reversed_recorded_order_without_actions() {
        let a = task("base/a", None, true);
        let b = task("base/b", None, true);
        let topology = AppliedLifecycleTopology::new(
            vec![AppliedDirectEdge {
                from: id("base/a"),
                to: id("base/b"),
                origin: "depends_on",
            }],
            Vec::new(),
            Vec::new(),
            Vec::new(),
        );
        let known = KnownState::empty().with_topology(topology);
        let desired = desired(vec![a.clone().into(), b.clone().into()]).with_orchestration(
            ResolvedOrchestration::new(
                Vec::new(),
                vec![
                    ResolvedResourceOrchestration::new(id("base/a"), None, vec![id("base/b")]),
                    ResolvedResourceOrchestration::new(id("base/b"), None, Vec::new()),
                ],
            ),
        );
        let mut actual = observation(
            "base/a",
            TaskObservationSource::Desired,
            TaskActual::Satisfied,
        );
        actual
            .insert(
                id("base/b"),
                TaskObservationSource::Desired,
                TaskActual::Satisfied,
            )
            .unwrap();
        let plan = plan(&desired, &known, &[old(&a), old(&b)], &actual);
        assert_reversed_order_block(&plan, "base/a", "base/b");
    }

    #[test]
    fn unchanged_file_and_task_known_ids_detect_reversed_historical_order() {
        let file = ResolvedFileLink::new(
            id("base/file"),
            path("loadout-order-reversal-source"),
            path("loadout-order-reversal-target"),
        )
        .unwrap();
        let task = task("base/task", None, true);
        let topology = AppliedLifecycleTopology::new(
            Vec::new(),
            vec![AppliedDirectEdge {
                from: id("base/file"),
                to: id("base/task"),
                origin: "depends_on",
            }],
            Vec::new(),
            Vec::new(),
        );
        let known = KnownState::new([KnownFileLink::from_resolved(&file)])
            .unwrap()
            .with_topology(topology);
        let desired = desired(vec![file.clone().into(), task.clone().into()]).with_orchestration(
            ResolvedOrchestration::new(
                Vec::new(),
                vec![
                    ResolvedResourceOrchestration::new(
                        id("base/file"),
                        None,
                        vec![id("base/task")],
                    ),
                    ResolvedResourceOrchestration::new(id("base/task"), None, Vec::new()),
                ],
            ),
        );
        let file_actual = ActualState::new([ActualFileLink::new(
            file.target_path().clone(),
            TargetObservation::ExpectedLink {
                link_target: file.link_target().clone(),
            },
        )
        .unwrap()])
        .unwrap();
        let task_actual = observation(
            "base/task",
            TaskObservationSource::Desired,
            TaskActual::Satisfied,
        );
        let plan = crate::planner::plan_with_tasks(
            &desired,
            &known,
            &file_actual,
            &ActualDirectoryLinkState::default(),
            &[old(&task)],
            &task_actual,
        );
        assert_reversed_order_block(&plan, "base/file", "base/task");
    }

    fn assert_reversed_order_block(
        plan: &crate::domain::plan::Plan,
        old_before: &str,
        old_after: &str,
    ) {
        assert!(!plan.is_executable());
        assert!(plan.resource_actions().is_empty());
        assert!(
            plan.diagnostics().iter().any(|diagnostic| matches!(
                diagnostic,
                Diagnostic::RecordedOrderConflict {
                    old_before: before,
                    old_after: after,
                    proposed_before,
                    proposed_after,
                    rebuild_set,
                    ..
                } if before.as_str() == old_before
                    && after.as_str() == old_after
                    && proposed_before.as_str() == old_after
                    && proposed_after.as_str() == old_before
                    && rebuild_set.iter().any(|id| id.as_str() == old_before)
                    && rebuild_set.iter().any(|id| id.as_str() == old_after)
            )),
            "{:?}",
            plan.diagnostics()
        );
    }
}
