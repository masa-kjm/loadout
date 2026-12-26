//! Pure eligibility and ordering for managed task updates.

use std::collections::{BTreeMap, BTreeSet};

use crate::domain::desired::{ResolvedDesired, ResolvedOrchestration, ResolvedResource};
use crate::domain::directory_copy::{KnownDirectoryCopy, ResolvedDirectoryCopy};
use crate::domain::hashes::task_definition_hash;
use crate::domain::ids::FullyQualifiedResourceId as ResourceId;
use crate::domain::known::KnownState;
use crate::domain::plan::{ActionRole, GraphAction, GraphDirectEdge, PlannedActionGraph};
use crate::domain::task::{KnownTask, TaskObservationSource};
use crate::planner::adoption::{self, AdoptionEffect, AdoptionObservations};

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct UpdateRequirements {
    pub(crate) graph: PlannedActionGraph,
    pub(crate) prerequisites: BTreeMap<ResourceId, BTreeSet<ResourceId>>,
    effects: BTreeMap<ResourceId, AdoptionEffect>,
}

impl UpdateRequirements {
    pub(crate) fn resources(&self) -> impl Iterator<Item = &ResourceId> {
        self.effects.keys()
    }

    pub(crate) fn verify(
        &self,
        ids: &BTreeSet<ResourceId>,
        actual: &AdoptionObservations<'_>,
    ) -> Result<(), String> {
        for id in ids {
            let effect = self
                .effects
                .get(id)
                .ok_or_else(|| format!("{id} lacks an update premise"))?;
            let source = if self.prerequisites.contains_key(id) {
                TaskObservationSource::Desired
            } else {
                TaskObservationSource::Old
            };
            adoption::verify(effect, source, actual)?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum Node<'a> {
    Resource(&'a ResourceId),
    StageStart(bool, &'a str),
    StageEnd(bool, &'a str),
}

type Predecessors<'a> = BTreeMap<Node<'a>, BTreeSet<Node<'a>>>;

fn stage<'a>(graph: &mut Predecessors<'a>, recorded: bool, id: &'a str, after: &'a [String]) {
    let start = Node::StageStart(recorded, id);
    graph
        .entry(Node::StageEnd(recorded, id))
        .or_default()
        .insert(start);
    graph
        .entry(start)
        .or_default()
        .extend(after.iter().map(|id| Node::StageEnd(recorded, id)));
}

fn membership<'a>(graph: &mut Predecessors<'a>, recorded: bool, id: &'a str, resource: Node<'a>) {
    graph
        .entry(resource)
        .or_default()
        .insert(Node::StageStart(recorded, id));
    graph
        .entry(Node::StageEnd(recorded, id))
        .or_default()
        .insert(resource);
}

fn predecessor_graph<'a>(
    orchestration: &'a ResolvedOrchestration,
    known: &'a KnownState,
) -> Predecessors<'a> {
    let mut graph = Predecessors::new();
    for phase in orchestration.stages() {
        stage(&mut graph, false, phase.id(), phase.after());
    }
    for resource in orchestration.resources() {
        let node = Node::Resource(resource.resource_id());
        graph
            .entry(node)
            .or_default()
            .extend(resource.depends_on().iter().map(Node::Resource));
        if let Some(phase) = resource.stage() {
            membership(&mut graph, false, phase, node);
        }
    }
    let topology = known.topology();
    for edge in topology
        .current_direct()
        .iter()
        .chain(topology.historical_direct())
    {
        graph
            .entry(Node::Resource(&edge.to))
            .or_default()
            .insert(Node::Resource(&edge.from));
    }
    for barrier in topology
        .current_barriers()
        .iter()
        .chain(topology.historical_barriers())
    {
        stage(&mut graph, true, &barrier.id, &barrier.after);
        for id in &barrier.members {
            membership(&mut graph, true, &barrier.id, Node::Resource(id));
        }
    }
    graph
}

fn prerequisites<'a>(
    graph: &Predecessors<'a>,
    id: &'a ResourceId,
) -> Result<BTreeSet<ResourceId>, String> {
    let root = Node::Resource(id);
    let mut stack = vec![(root, false)];
    let mut active = BTreeSet::new();
    let mut visited = BTreeSet::new();
    while let Some((node, exiting)) = stack.pop() {
        if exiting {
            active.remove(&node);
            visited.insert(node);
        } else if !visited.contains(&node) {
            if !active.insert(node) {
                return Err(format!(
                    "{id} has conflicting or cyclic prerequisite ordering"
                ));
            }
            stack.push((node, true));
            stack.extend(
                graph
                    .get(&node)
                    .into_iter()
                    .flatten()
                    .map(|next| (*next, false)),
            );
        }
    }
    Ok(visited
        .into_iter()
        .filter_map(|node| match node {
            Node::Resource(id) if node != root => Some(id.clone()),
            _ => None,
        })
        .collect())
}

pub(crate) fn select_prerequisites<'a>(
    candidates: impl IntoIterator<Item = &'a ResourceId>,
    orchestration: &ResolvedOrchestration,
    known: &KnownState,
) -> Result<BTreeMap<ResourceId, BTreeSet<ResourceId>>, String> {
    let ancestry = predecessor_graph(orchestration, known);
    candidates
        .into_iter()
        .map(|id| Ok((id.clone(), prerequisites(&ancestry, id)?)))
        .collect()
}

pub(crate) fn prepare(
    selected: BTreeMap<ResourceId, BTreeSet<ResourceId>>,
    desired: &ResolvedDesired,
    trees: &[ResolvedDirectoryCopy],
    known: &KnownState,
    known_tasks: &[KnownTask],
    known_trees: &[KnownDirectoryCopy],
) -> Result<UpdateRequirements, String> {
    if let Some(conflict) =
        super::task::validate_task_identities(desired, known, known_tasks).first()
    {
        return Err(format!("task effect claim conflict: {conflict:?}"));
    }
    let current = desired
        .variants()
        .iter()
        .map(|resource| (resource.resource_id(), resource))
        .collect::<BTreeMap<_, _>>();
    let current_trees = trees
        .iter()
        .map(|tree| (&tree.resource_id, tree))
        .collect::<BTreeMap<_, _>>();
    let old_tasks = known_tasks
        .iter()
        .map(|task| (&task.resource_id, task))
        .collect::<BTreeMap<_, _>>();
    let mut required = BTreeSet::new();
    for (id, predecessors) in &selected {
        let Some(ResolvedResource::Task(task)) = current.get(id) else {
            return Err(format!("{id} is absent from Desired tasks"));
        };
        if task.apply().capture.is_some() {
            return Err(format!("{id} declares capture and cannot be updated"));
        }
        required.insert(id.clone());
        required.extend(predecessors.iter().cloned());
    }
    let mut effects = BTreeMap::new();
    for id in required {
        let effect = adoption::desired_effect(&id, &current, &current_trees)?;
        let unchanged = match &effect {
            AdoptionEffect::File(file) => known.get_variant(&id) == Some(file),
            AdoptionEffect::DirectoryCopy(tree) => known_trees.iter().any(|old| old == tree),
            AdoptionEffect::Task(_) => {
                matches!(current.get(&id), Some(ResolvedResource::Task(task))
                if old_tasks.get(&id).is_some_and(|old| old.definition_hash == task_definition_hash(task)))
            }
        };
        if !unchanged {
            return Err(format!(
                "{id} lacks Known matching its current definition and effect"
            ));
        }
        effects.insert(id, effect);
    }
    let graph = projected_graph(&selected)?;
    Ok(UpdateRequirements {
        graph,
        prerequisites: selected,
        effects,
    })
}

fn projected_graph(
    selected: &BTreeMap<ResourceId, BTreeSet<ResourceId>>,
) -> Result<PlannedActionGraph, String> {
    let mut graph = PlannedActionGraph::default();
    let mut incoming = BTreeMap::new();
    let mut outgoing = BTreeMap::<&ResourceId, Vec<&ResourceId>>::new();
    for (id, predecessors) in selected {
        graph.actions.push(GraphAction {
            id: id.as_str().to_owned(),
            resource_id: id.clone(),
            role: ActionRole::CurrentChange,
            topology_authority: Default::default(),
            topology_delta: Default::default(),
        });
        let mut count = 0;
        for predecessor in predecessors.iter().filter(|p| selected.contains_key(*p)) {
            graph.direct_edges.push(GraphDirectEdge {
                from: predecessor.as_str().to_owned(),
                to: id.as_str().to_owned(),
                origin: "depends_on",
            });
            outgoing.entry(predecessor).or_default().push(id);
            count += 1;
        }
        incoming.insert(id, count);
    }
    graph
        .direct_edges
        .sort_by(|a, b| (&a.from, &a.to).cmp(&(&b.from, &b.to)));
    let mut ready = incoming
        .iter()
        .filter_map(|(&id, &count)| (count == 0).then_some(id))
        .collect::<BTreeSet<_>>();
    while let Some(id) = ready.pop_first() {
        graph.schedule.push(id.as_str().to_owned());
        for successor in outgoing.get(id).into_iter().flatten() {
            let count = incoming.get_mut(successor).expect("known successor");
            *count -= 1;
            if *count == 0 {
                ready.insert(successor);
            }
        }
    }
    if graph.schedule.len() != graph.actions.len() {
        return Err("cyclic update schedule".into());
    }
    Ok(graph)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::desired::{ResolvedResourceOrchestration, ResolvedStage};
    use crate::domain::ids::ProfileId;
    use crate::domain::known::{AppliedDirectEdge, AppliedLifecycleTopology};

    fn prepare<'a>(
        candidates: impl IntoIterator<Item = &'a ResourceId>,
        desired: &ResolvedDesired,
        known_tasks: &[KnownTask],
    ) -> Result<UpdateRequirements, String> {
        let known = KnownState::empty();
        let selected = select_prerequisites(candidates, desired.orchestration(), &known)?;
        super::prepare(selected, desired, &[], &known, known_tasks, &[])
    }

    fn id(name: &str) -> ResourceId {
        ResourceId::parse(name).unwrap()
    }

    fn task(name: &str, key: Option<&str>, capture: bool) -> crate::domain::task::ResolvedTask {
        use crate::domain::task::{
            ResolvedTask, TaskApply, TaskCaptureField, TaskCaptureSource, TaskCaptureType,
            TaskExecution, TaskProcess, TaskRemoval, TaskRun, TaskStdin,
        };

        let observe = TaskExecution {
            run: TaskRun::Process(TaskProcess {
                executable: "observe".into(),
                arguments: Vec::new(),
            }),
            working_directory: std::env::temp_dir().to_string_lossy().into_owned(),
            inherit_env: Vec::new(),
            stdin: TaskStdin::Closed,
            timeout_seconds: Some(15),
        };
        ResolvedTask::new(
            id(name),
            key.map(str::to_owned),
            observe.clone(),
            TaskApply {
                execution: observe,
                capture: capture.then(|| {
                    BTreeMap::from([(
                        "received".into(),
                        TaskCaptureField {
                            source: TaskCaptureSource::StdoutJson,
                            pointer: "/received".into(),
                            value_type: TaskCaptureType::Boolean,
                            secret: false,
                            max_bytes: None,
                        },
                    )])
                }),
            },
            TaskRemoval::Persistent,
        )
    }

    fn known_task(task: &crate::domain::task::ResolvedTask) -> KnownTask {
        KnownTask {
            resource_id: task.resource_id().clone(),
            definition_hash: task_definition_hash(task),
            effect_key: task.effect_key().map(str::to_owned),
            observe: task.observe().clone(),
            removal: task.removal().clone(),
        }
    }

    #[test]
    fn invalid_candidate_blocks_a_mixed_batch_and_claims_include_non_candidates() {
        let good = task("base/first", Some("first"), false);
        let second = task("base/second", Some("second"), false);
        let captured = task("base/second", Some("second"), true);
        let changed = task("base/second", None, false);
        let other = task("base/third", Some("second"), false);
        let known_good = known_task(&good);
        let known_second = known_task(&second);
        let candidates = [good.resource_id(), second.resource_id()];
        let root = ProfileId::parse("base").unwrap();
        for (task, known_tasks, third, diagnostic) in [
            (&second, vec![known_good.clone()], None, "lacks Known"),
            (
                &changed,
                vec![known_good.clone(), known_second.clone()],
                None,
                "lacks Known",
            ),
            (
                &captured,
                vec![known_good.clone(), known_task(&captured)],
                None,
                "declares capture",
            ),
            (
                &second,
                vec![known_good.clone(), known_second.clone()],
                Some(other),
                "claim conflict",
            ),
        ] {
            let resources = [Some(good.clone()), Some(task.clone()), third]
                .into_iter()
                .flatten();
            let desired = ResolvedDesired::new(root.clone(), resources).unwrap();
            assert!(
                prepare(candidates, &desired, &known_tasks)
                    .unwrap_err()
                    .contains(diagnostic),
                "{diagnostic}",
            );
        }
    }

    #[test]
    fn every_candidate_requires_its_own_satisfied_observation() {
        use crate::domain::task::{TaskActual, TaskActualState, TaskInspectionError};

        let first = task("base/first", None, false);
        let second = task("base/second", None, false);
        let ids = [first.resource_id(), second.resource_id()];
        let desired = ResolvedDesired::new(
            ProfileId::parse("base").unwrap(),
            [second.clone(), first.clone()],
        )
        .unwrap();
        let plan = prepare(ids, &desired, &[known_task(&first), known_task(&second)]).unwrap();
        assert_eq!(plan.graph.schedule, ["base/first", "base/second"]);
        let required = plan.resources().cloned().collect();
        for (observation, acceptable) in [
            (None, false),
            (Some(TaskActual::Unobserved), false),
            (Some(TaskActual::Unsatisfied), false),
            (
                Some(TaskActual::InspectionError(TaskInspectionError::Timeout)),
                false,
            ),
            (Some(TaskActual::Satisfied), true),
        ] {
            let mut tasks = TaskActualState::default();
            tasks
                .insert(
                    first.resource_id().clone(),
                    TaskObservationSource::Desired,
                    TaskActual::Satisfied,
                )
                .unwrap();
            if let Some(observation) = observation {
                tasks
                    .insert(
                        second.resource_id().clone(),
                        TaskObservationSource::Desired,
                        observation,
                    )
                    .unwrap();
            }
            assert_eq!(
                plan.verify(
                    &required,
                    &AdoptionObservations {
                        files: &Default::default(),
                        directory_links: &Default::default(),
                        trees: &BTreeMap::new(),
                        tasks: &tasks,
                        disjoint: &BTreeSet::new(),
                    }
                )
                .is_ok(),
                acceptable
            );
        }
    }

    #[test]
    fn projects_unchanged_predecessors_and_empty_stages_in_id_order() {
        let first = id("base/z-first");
        let middle = id("base/middle");
        let last = id("base/a-last");
        let independent = id("base/independent");
        let desired = ResolvedDesired::new(
            ProfileId::parse("base").unwrap(),
            std::iter::empty::<ResolvedResource>(),
        )
        .unwrap()
        .with_orchestration(ResolvedOrchestration::new(
            vec![
                ResolvedStage::new("last".into(), vec!["empty".into()]),
                ResolvedStage::new("empty".into(), vec!["early".into()]),
                ResolvedStage::new("early".into(), vec![]),
            ],
            vec![
                ResolvedResourceOrchestration::new(last.clone(), Some("last".into()), vec![]),
                ResolvedResourceOrchestration::new(
                    middle.clone(),
                    Some("early".into()),
                    vec![first.clone()],
                ),
            ],
        ));
        let known = KnownState::empty();
        let ancestry = predecessor_graph(desired.orchestration(), &known);
        let predecessors = prerequisites(&ancestry, &last).unwrap();
        assert_eq!(predecessors, BTreeSet::from([first.clone(), middle]));
        let selected = BTreeMap::from([
            (last.clone(), predecessors),
            (independent.clone(), BTreeSet::new()),
            (first.clone(), BTreeSet::new()),
        ]);
        let graph = projected_graph(&selected).unwrap();
        assert_eq!(
            graph.schedule,
            [independent.as_str(), first.as_str(), last.as_str()]
        );
        assert_eq!(
            graph.direct_edges,
            [GraphDirectEdge {
                from: first.as_str().to_owned(),
                to: last.as_str().to_owned(),
                origin: "depends_on",
            }]
        );
    }

    #[test]
    fn rejects_a_current_path_that_reverses_a_recorded_relation() {
        let first = id("base/first");
        let second = id("base/second");
        let desired = ResolvedDesired::new(
            ProfileId::parse("base").unwrap(),
            std::iter::empty::<ResolvedResource>(),
        )
        .unwrap()
        .with_orchestration(ResolvedOrchestration::new(
            Vec::new(),
            vec![ResolvedResourceOrchestration::new(
                first.clone(),
                None,
                vec![second.clone()],
            )],
        ));
        let known = KnownState::empty().with_topology(AppliedLifecycleTopology::new(
            vec![AppliedDirectEdge {
                from: first.clone(),
                to: second,
                origin: "depends_on",
            }],
            Vec::new(),
            Vec::new(),
            Vec::new(),
        ));
        let ancestry = predecessor_graph(desired.orchestration(), &known);
        assert!(
            prerequisites(&ancestry, &first)
                .unwrap_err()
                .contains("cyclic")
        );
    }
}
