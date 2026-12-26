//! Pure Desired/Known/Actual classification and deterministic plan construction.

pub(crate) mod action_graph;
pub(crate) mod adoption;
#[allow(dead_code)]
pub(crate) mod directory_copy;
pub(crate) mod directory_link;
pub(crate) mod file_copy;
pub(crate) mod file_link;
pub(crate) mod ordering;
pub(crate) mod task;
pub(crate) mod update;

use crate::domain::actual::ActualState;
use crate::domain::desired::ResolvedDesired;
use crate::domain::diagnostic::Diagnostic;
use crate::domain::directory_link::ActualDirectoryLinkState;
use crate::domain::known::KnownState;
use crate::domain::plan::{Plan, PlannedResourceAction};
use crate::domain::task::{KnownTask, TaskActualState};
use crate::planner::action_graph::schedule;

/// One resource planner's private contribution to the aggregate plan.
pub(super) struct PlanContribution {
    resource_actions: Vec<PlannedResourceAction>,
    diagnostics: Vec<Diagnostic>,
}

impl PlanContribution {
    pub(super) fn new(
        resource_actions: impl IntoIterator<Item = PlannedResourceAction>,
        diagnostics: impl IntoIterator<Item = Diagnostic>,
    ) -> Self {
        Self {
            resource_actions: resource_actions.into_iter().collect(),
            diagnostics: diagnostics.into_iter().collect(),
        }
    }
}

/// Builds the one closed mixed-effect plan without performing filesystem access.
pub(crate) fn plan(desired: &ResolvedDesired, known: &KnownState, actual: &ActualState) -> Plan {
    let links = file_link::contribute(desired, known, actual);
    let copies = file_copy::contribute(desired, known, actual);
    let mut actions = links.resource_actions;
    actions.extend(copies.resource_actions);
    let graph = schedule(desired, known, &actions);
    let graph_diagnostics = graph.diagnostics().to_vec();
    let graph_plan = graph.plan_graph();
    actions = graph.into_actions(actions);
    Plan::new_with_graph(
        actions,
        links
            .diagnostics
            .into_iter()
            .chain(copies.diagnostics)
            .chain(graph_diagnostics),
        graph_plan,
    )
    .expect("independent resource planners preserve globally unique desired targets")
}

/// Builds a plan with DirectoryLink observations supplied by the dedicated no-follow inspector.
pub(crate) fn plan_with_directory_links(
    desired: &ResolvedDesired,
    known: &KnownState,
    actual: &ActualState,
    directory_actual: &ActualDirectoryLinkState,
) -> Plan {
    let links = file_link::contribute(desired, known, actual);
    let copies = file_copy::contribute(desired, known, actual);
    let directories = directory_link::contribute(desired, known, directory_actual);
    let mut actions = links.resource_actions;
    actions.extend(copies.resource_actions);
    actions.extend(directories.resource_actions);
    let graph = schedule(desired, known, &actions);
    let graph_diagnostics = graph.diagnostics().to_vec();
    let graph_plan = graph.plan_graph();
    actions = graph.into_actions(actions);
    Plan::new_with_graph(
        actions,
        links
            .diagnostics
            .into_iter()
            .chain(copies.diagnostics)
            .chain(directories.diagnostics)
            .chain(graph_diagnostics),
        graph_plan,
    )
    .expect("independent resource planners preserve globally unique desired targets")
}

/// Plans prevalidated task facts with file effects while normal command entry remains gated.
pub(crate) fn plan_with_tasks(
    desired: &ResolvedDesired,
    known: &KnownState,
    actual: &ActualState,
    directory_actual: &ActualDirectoryLinkState,
    known_tasks: &[KnownTask],
    task_actual: &TaskActualState,
) -> Plan {
    plan_with_contributions(
        desired,
        known,
        actual,
        directory_actual,
        known_tasks,
        task_actual,
        PlanContribution::new([], []),
        &[],
        false,
    )
}

/// Plans all schema-8 candidate effects in the same graph as existing file and Task actions.
#[allow(dead_code, clippy::too_many_arguments)]
pub(crate) fn plan_with_directory_copies(
    desired: &ResolvedDesired,
    known: &KnownState,
    actual: &ActualState,
    directory_actual: &ActualDirectoryLinkState,
    known_tasks: &[KnownTask],
    task_actual: &TaskActualState,
    trees: &[crate::domain::directory_copy::ResolvedDirectoryCopy],
    known_trees: &[crate::domain::directory_copy::KnownDirectoryCopy],
    tree_actual: &std::collections::BTreeMap<
        crate::domain::paths::ResolvedPath,
        crate::domain::directory_copy::DirectoryCopyTarget,
    >,
) -> Plan {
    let identity_diagnostics =
        directory_copy::identity_conflicts(desired, known, known_tasks, trees, known_trees);
    if !identity_diagnostics.is_empty() {
        return Plan::new_with_resource_actions([], identity_diagnostics)
            .expect("blocked plan has no actions");
    }
    plan_with_contributions(
        desired,
        known,
        actual,
        directory_actual,
        known_tasks,
        task_actual,
        directory_copy::contribute(trees, known_trees, tree_actual),
        known_trees,
        true,
    )
}

#[allow(clippy::too_many_arguments)]
fn plan_with_contributions(
    desired: &ResolvedDesired,
    known: &KnownState,
    actual: &ActualState,
    directory_actual: &ActualDirectoryLinkState,
    known_tasks: &[KnownTask],
    task_actual: &TaskActualState,
    trees: PlanContribution,
    known_trees: &[crate::domain::directory_copy::KnownDirectoryCopy],
    directory_copy_candidate: bool,
) -> Plan {
    let links = file_link::contribute(desired, known, actual);
    let copies = file_copy::contribute(desired, known, actual);
    let directories = directory_link::contribute(desired, known, directory_actual);
    let tasks = task::contribute(desired, known, known_tasks, task_actual);
    let mut actions = links.resource_actions;
    actions.extend(copies.resource_actions);
    actions.extend(directories.resource_actions);
    actions.extend(tasks.resource_actions);
    actions.extend(trees.resource_actions);
    let known_ids = known_tasks
        .iter()
        .map(|task| &task.resource_id)
        .chain(known_trees.iter().map(|tree| &tree.resource_id));
    let graph = if directory_copy_candidate {
        action_graph::schedule_directory_copy_candidate(desired, known, known_ids, &actions)
    } else {
        action_graph::schedule_with_known_ids(desired, known, known_ids, &actions)
    };
    let graph_diagnostics = graph.diagnostics().to_vec();
    let graph_plan = graph.plan_graph();
    actions = graph.into_actions(actions);
    Plan::new_with_graph(
        actions,
        links
            .diagnostics
            .into_iter()
            .chain(copies.diagnostics)
            .chain(directories.diagnostics)
            .chain(tasks.diagnostics)
            .chain(trees.diagnostics)
            .chain(graph_diagnostics),
        graph_plan,
    )
    .expect("resource planners preserve independent task and target identities")
}
