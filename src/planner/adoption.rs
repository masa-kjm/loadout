//! Pure validation and topology publication for an explicitly chosen batch.

use std::collections::{BTreeMap, BTreeSet};

use crate::domain::actual::{
    ActualResource, ActualState, CopyTargetObservation, TargetObservation,
};
use crate::domain::desired::{ResolvedDesired, ResolvedResource};
use crate::domain::directory_copy::{
    DirectoryCopyTarget, KnownDirectoryCopy, ResolvedDirectoryCopy,
};
use crate::domain::directory_link::ActualDirectoryLinkState;
use crate::domain::hashes::{DefinitionHash, task_definition_hash};
use crate::domain::ids::FullyQualifiedResourceId;
use crate::domain::known::{
    AppliedLifecycleTopology, KnownDirectoryLink, KnownFileCopy, KnownFileLink, KnownResource,
    KnownState, TopologyAuthority, TopologyDelta,
};
use crate::domain::paths::ResolvedPath;
use crate::domain::task::{
    KnownTask, ResolvedTask, TaskActual, TaskActualState, TaskArgument, TaskExecution,
    TaskObservationSource, TaskRemoval, TaskRun,
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum AdoptionEffect {
    File(KnownResource),
    DirectoryCopy(KnownDirectoryCopy),
    Task(FullyQualifiedResourceId),
}

impl AdoptionEffect {
    pub(crate) fn resource_id(&self) -> &FullyQualifiedResourceId {
        match self {
            Self::File(effect) => effect.resource_id(),
            Self::DirectoryCopy(effect) => &effect.resource_id,
            Self::Task(id) => id,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct AdoptionProposal {
    additions: Vec<AdoptionEffect>,
    task_hashes: BTreeMap<FullyQualifiedResourceId, DefinitionHash>,
    topology_steps: Vec<(TopologyAuthority, TopologyDelta)>,
    topology: AppliedLifecycleTopology,
}

impl AdoptionProposal {
    pub(crate) fn additions(&self) -> &[AdoptionEffect] {
        &self.additions
    }

    pub(crate) fn topology_steps(&self) -> &[(TopologyAuthority, TopologyDelta)] {
        &self.topology_steps
    }

    pub(crate) fn topology(&self) -> &AppliedLifecycleTopology {
        &self.topology
    }

    pub(crate) fn task_definition_hash(
        &self,
        id: &FullyQualifiedResourceId,
    ) -> Option<&DefinitionHash> {
        self.task_hashes.get(id)
    }
}

pub(crate) struct AdoptionRequirements {
    pub(crate) selected: BTreeSet<FullyQualifiedResourceId>,
    pub(crate) prerequisites: BTreeSet<FullyQualifiedResourceId>,
    prerequisite_effects: Vec<AdoptionEffect>,
    proposal: AdoptionProposal,
}

pub(crate) struct AdoptionObservations<'a> {
    pub(crate) files: &'a ActualState,
    pub(crate) directory_links: &'a ActualDirectoryLinkState,
    pub(crate) trees: &'a BTreeMap<ResolvedPath, DirectoryCopyTarget>,
    pub(crate) tasks: &'a TaskActualState,
    pub(crate) disjoint: &'a BTreeSet<FullyQualifiedResourceId>,
}

impl AdoptionRequirements {
    /// Releases the proposal only after every selected and prerequisite effect has fresh proof.
    pub(crate) fn propose(
        &self,
        actual: AdoptionObservations<'_>,
    ) -> Result<AdoptionProposal, String> {
        for effect in &self.prerequisite_effects {
            verify(effect, TaskObservationSource::Old, &actual)?;
        }
        for effect in self.proposal.additions() {
            verify(effect, TaskObservationSource::Desired, &actual)?;
        }
        Ok(self.proposal.clone())
    }
}

pub(crate) fn prepare(
    ids: &[FullyQualifiedResourceId],
    desired: &ResolvedDesired,
    trees: &[ResolvedDirectoryCopy],
    known: &KnownState,
    known_tasks: &[KnownTask],
    known_trees: &[KnownDirectoryCopy],
) -> Result<AdoptionRequirements, String> {
    let selected: BTreeSet<_> = ids.iter().cloned().collect();
    if selected.is_empty() {
        return Err("adoption requires at least one resource ID".into());
    }
    if selected.len() != ids.len() {
        return Err("adoption resource IDs must be unique".into());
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
    let old_trees = known_trees
        .iter()
        .map(|tree| (&tree.resource_id, tree))
        .collect::<BTreeMap<_, _>>();
    let additional_known = old_tasks
        .keys()
        .chain(old_trees.keys())
        .map(|id| (*id).clone())
        .collect::<BTreeSet<_>>();
    let known_ids = known
        .variants()
        .map(|effect| effect.resource_id().clone())
        .chain(additional_known.iter().cloned())
        .collect::<BTreeSet<_>>();
    if known_ids.len() != known.variants().len() + known_tasks.len() + known_trees.len()
        || current_trees.len() != trees.len()
        || current_trees.keys().any(|id| current.contains_key(id))
    {
        return Err("adoption inputs contain conflicting resource identities".into());
    }
    let mut additions = BTreeMap::new();
    let mut task_hashes = BTreeMap::new();
    for id in &selected {
        if known_ids.contains(id) {
            return Err(format!("{id} is already Known"));
        }
        let effect = desired_effect(id, &current, &current_trees)?;
        if let Some(ResolvedResource::Task(task)) = current.get(id).copied() {
            validate_task(task)?;
            task_hashes.insert(id.clone(), task_definition_hash(task));
        }
        additions.insert(id.clone(), effect);
    }
    if let Some(conflict) =
        super::task::validate_task_identities(desired, known, known_tasks).first()
    {
        return Err(format!("task effect claim conflict: {conflict:?}"));
    }
    let graph = super::action_graph::schedule_adoption(desired, known, additional_known, &selected);
    if let Some(diagnostic) = graph.diagnostics().first() {
        return Err(format!("adoption ordering is unproved: {diagnostic:?}"));
    }
    let graph = graph.plan_graph();
    let mut nodes = graph
        .actions
        .into_iter()
        .map(|node| (node.id.clone(), node))
        .collect::<BTreeMap<_, _>>();
    let mut topology = known.topology().clone();
    let mut proposal = AdoptionProposal {
        additions: Vec::with_capacity(selected.len()),
        task_hashes,
        topology_steps: Vec::with_capacity(selected.len()),
        topology: AppliedLifecycleTopology::default(),
    };
    for id in graph.schedule {
        let node = nodes.remove(&id).expect("schedule is verified");
        let effect = additions
            .remove(&node.resource_id)
            .expect("schedule uses selected IDs");
        topology = topology
            .transition(&node.topology_authority, &node.topology_delta)
            .map_err(|error| format!("invalid adoption topology transition: {error}"))?;
        proposal.additions.push(effect);
        proposal
            .topology_steps
            .push((node.topology_authority, node.topology_delta));
    }
    validate_applied_topology(&topology, &known_ids, &selected)?;
    let prerequisites = prerequisites(desired, &topology, &selected);
    let prerequisite_effects = prerequisites.iter().map(|id| {
        let effect = desired_effect(id, &current, &current_trees)
            .map_err(|_| format!("{id} is a stale adoption prerequisite"))?;
        let unchanged = match &effect {
            AdoptionEffect::File(file) => known.get_variant(id) == Some(file),
            AdoptionEffect::DirectoryCopy(tree) => old_trees.get(id).copied() == Some(tree),
            AdoptionEffect::Task(_) => matches!(current.get(id).copied(), Some(ResolvedResource::Task(task))
                if old_tasks.get(id).is_some_and(|known| known.definition_hash == task_definition_hash(task))),
        };
        if unchanged {
            Ok(effect)
        } else {
            Err(format!("{id} is an adoption prerequisite without unchanged Known"))
        }
    }).collect::<Result<Vec<_>, _>>()?;
    proposal.topology = topology;
    Ok(AdoptionRequirements {
        selected,
        prerequisites,
        prerequisite_effects,
        proposal,
    })
}

pub(super) fn desired_effect(
    id: &FullyQualifiedResourceId,
    current: &BTreeMap<&FullyQualifiedResourceId, &ResolvedResource>,
    current_trees: &BTreeMap<&FullyQualifiedResourceId, &ResolvedDirectoryCopy>,
) -> Result<AdoptionEffect, String> {
    Ok(match current.get(id) {
        Some(ResolvedResource::FileLink(link)) => {
            AdoptionEffect::File(KnownFileLink::from_resolved(link).into())
        }
        Some(ResolvedResource::FileCopy(copy)) => {
            AdoptionEffect::File(KnownFileCopy::from_resolved(copy).into())
        }
        Some(ResolvedResource::DirectoryLink(link)) => {
            AdoptionEffect::File(KnownDirectoryLink::from_resolved(link).into())
        }
        Some(ResolvedResource::Task(_)) => AdoptionEffect::Task(id.clone()),
        None => {
            let tree = current_trees
                .get(id)
                .ok_or_else(|| format!("{id} is absent from default Desired"))?;
            AdoptionEffect::DirectoryCopy(
                super::directory_copy::desired_effect(tree)
                    .map_err(|reason| format!("{id} has an invalid tree definition: {reason:?}"))?,
            )
        }
    })
}

fn validate_task(task: &ResolvedTask) -> Result<(), String> {
    if task.apply().capture.is_some() {
        return Err(format!(
            "{} declares apply capture fields",
            task.resource_id()
        ));
    }
    let executions = [task.observe(), &task.apply().execution];
    let remove = match task.removal() {
        TaskRemoval::Remove { execution } => Some(execution.as_ref()),
        TaskRemoval::Persistent => None,
    };
    if executions
        .into_iter()
        .chain(remove)
        .any(requires_managed_data)
    {
        return Err(format!(
            "{} requires unavailable managed data",
            task.resource_id()
        ));
    }
    Ok(())
}

fn requires_managed_data(execution: &TaskExecution) -> bool {
    let arguments = match &execution.run {
        TaskRun::Process(process) => &process.arguments,
        TaskRun::Script(script) => &script.arguments,
        TaskRun::Shell(_) => return false,
    };
    arguments
        .iter()
        .any(|argument| matches!(argument, TaskArgument::ManagedData { .. }))
}

/// Collects declared and recorded premises before the application requests permission to observe.
fn prerequisites(
    desired: &ResolvedDesired,
    topology: &AppliedLifecycleTopology,
    selected: &BTreeSet<FullyQualifiedResourceId>,
) -> BTreeSet<FullyQualifiedResourceId> {
    let recorded = topology
        .current_barriers()
        .iter()
        .chain(topology.historical_barriers())
        .map(|barrier| (barrier.id.as_str(), barrier))
        .collect::<BTreeMap<_, _>>();
    let orchestration = desired.orchestration();
    let declared = orchestration
        .stages()
        .iter()
        .map(|stage| (stage.id(), stage))
        .collect::<BTreeMap<_, _>>();
    let mut required = BTreeSet::new();
    let mut phases = Vec::new();
    for resource in orchestration
        .resources()
        .iter()
        .filter(|resource| selected.contains(resource.resource_id()))
    {
        required.extend(resource.depends_on().iter().cloned());
        if let Some(stage) = resource.stage().and_then(|id| declared.get(id)) {
            phases.extend(stage.after().iter().map(String::as_str));
        }
    }
    let mut effective_predecessors = BTreeSet::new();
    while let Some(phase) = phases.pop() {
        if effective_predecessors.insert(phase)
            && let Some(stage) = declared.get(phase)
        {
            phases.extend(stage.after().iter().map(String::as_str));
        }
    }
    required.extend(
        orchestration
            .resources()
            .iter()
            .filter(|resource| {
                resource
                    .stage()
                    .is_some_and(|stage| effective_predecessors.contains(stage))
            })
            .map(|resource| resource.resource_id().clone()),
    );

    for barrier in recorded.values() {
        if barrier.members.iter().any(|id| selected.contains(id)) {
            phases.extend(barrier.after.iter().map(String::as_str));
        }
    }
    let mut seen = BTreeSet::new();
    while let Some(phase) = phases.pop() {
        if seen.insert(phase)
            && let Some(barrier) = recorded.get(phase)
        {
            required.extend(barrier.members.iter().cloned());
            phases.extend(barrier.after.iter().map(String::as_str));
        }
    }
    required.retain(|id| !selected.contains(id));
    required
}

pub(super) fn verify(
    effect: &AdoptionEffect,
    source: TaskObservationSource,
    actual: &AdoptionObservations<'_>,
) -> Result<(), String> {
    let id = effect.resource_id();
    if !matches!(effect, AdoptionEffect::Task(_)) && !actual.disjoint.contains(id) {
        return Err(format!("{id} has an unsafe or conflicting path claim"));
    }
    let matches = match effect {
        AdoptionEffect::File(KnownResource::FileLink(link)) => actual
            .files
            .get(link.target_path())
            .is_some_and(|observed| exact_link(observed.observation(), link.link_target())),
        AdoptionEffect::File(KnownResource::FileCopy(copy)) => matches!(
            actual.files.get_variant(copy.target_path()),
            Some(ActualResource::FileCopy(observed))
                if matches!(observed.observation(), CopyTargetObservation::ExpectedCopy { content_fingerprint }
                    | CopyTargetObservation::OtherRegularFile { content_fingerprint }
                    if content_fingerprint == copy.content_fingerprint())
        ),
        AdoptionEffect::File(KnownResource::DirectoryLink(link)) => actual
            .directory_links
            .get(link.target_path())
            .is_some_and(|observed| exact_link(observed, link.link_target())),
        AdoptionEffect::DirectoryCopy(tree) => matches!(
            actual.trees.get(&tree.definition.target_path),
            Some(DirectoryCopyTarget::Complete(digest)) if digest == tree.applied_tree.fingerprint()
        ),
        AdoptionEffect::Task(_) => actual.tasks.get(id, source) == Some(TaskActual::Satisfied),
    };
    if matches {
        Ok(())
    } else {
        Err(format!(
            "{id} does not have a freshly verified exact effect"
        ))
    }
}

fn exact_link(
    observation: &TargetObservation,
    expected: &crate::domain::file_link::LinkTarget,
) -> bool {
    matches!(observation, TargetObservation::ExpectedLink { link_target }
        | TargetObservation::MatchingUnmanagedLink { link_target } if link_target == expected)
}

/// Verifies combined resource and barrier reachability without expanding stages to pairwise edges.
fn validate_applied_topology(
    topology: &AppliedLifecycleTopology,
    known: &BTreeSet<FullyQualifiedResourceId>,
    selected: &BTreeSet<FullyQualifiedResourceId>,
) -> Result<(), String> {
    #[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
    enum Node<'a> {
        Resource(&'a FullyQualifiedResourceId),
        StageStart(&'a str),
        StageEnd(&'a str),
    }

    let mut edges = BTreeMap::<Node<'_>, BTreeSet<Node<'_>>>::new();
    let mut incoming = BTreeMap::<Node<'_>, usize>::new();
    let mut add_edge = |from, to| {
        incoming.entry(from).or_default();
        if edges.entry(from).or_default().insert(to) {
            *incoming.entry(to).or_default() += 1;
        }
    };
    let known_after = |id: &FullyQualifiedResourceId| known.contains(id) || selected.contains(id);
    for edge in topology
        .current_direct()
        .iter()
        .chain(topology.historical_direct())
    {
        if !known_after(&edge.from) || !known_after(&edge.to) {
            return Err("adoption topology includes an unknown direct endpoint".into());
        }
        add_edge(Node::Resource(&edge.from), Node::Resource(&edge.to));
    }
    for barrier in topology
        .current_barriers()
        .iter()
        .chain(topology.historical_barriers())
    {
        for member in &barrier.members {
            if !known_after(member) {
                return Err("adoption topology includes an unknown stage member".into());
            }
            add_edge(Node::StageStart(&barrier.id), Node::Resource(member));
            add_edge(Node::Resource(member), Node::StageEnd(&barrier.id));
        }
        for predecessor in &barrier.after {
            add_edge(Node::StageEnd(predecessor), Node::StageStart(&barrier.id));
        }
    }
    let mut ready = incoming
        .iter()
        .filter_map(|(node, count)| (*count == 0).then_some(*node))
        .collect::<Vec<_>>();
    let mut visited = 0;
    while let Some(node) = ready.pop() {
        visited += 1;
        for successor in edges.get(&node).into_iter().flatten() {
            let count = incoming
                .get_mut(successor)
                .expect("all endpoints have counts");
            *count -= 1;
            if *count == 0 {
                ready.push(*successor);
            }
        }
    }
    if visited == incoming.len() {
        Ok(())
    } else {
        Err("adoption topology contains an ordering cycle".into())
    }
}

#[cfg(test)]
mod tests;
