//! Compatibility for state-only handoffs recorded with an append-only stage delta.

use super::*;

pub(crate) struct OwnershipRecovery {
    pub(crate) operation_id: String,
    pub(crate) action_id: String,
    pub(crate) action: RecordedAction,
    old_id: FullyQualifiedResourceId,
    topology: AppliedLifecycleTopology,
    update: RecordedKnownStateUpdate,
}

impl OwnershipRecovery {
    pub(crate) fn diagnostic(&self, reason: &str) -> String {
        diagnostic(
            &self.operation_id,
            &self.action_id,
            &self.old_id,
            self.action.resource_id(),
            reason,
        )
    }
}

pub(super) fn diagnostic(
    operation_id: &str,
    action_id: &str,
    old_id: &FullyQualifiedResourceId,
    new_id: &FullyQualifiedResourceId,
    reason: &str,
) -> String {
    format!(
        "operation {operation_id}, action {action_id}, ownership handoff {old_id} -> {new_id}: {reason}. Preserve the state and target and report the failure with the Loadout version"
    )
}

impl TaskStateDocument {
    pub(crate) fn prepare_ownership_recovery(
        &self,
    ) -> Result<Result<Option<OwnershipRecovery>, String>, TaskDocumentError> {
        let Some(operation) = self
            .operation()
            .filter(|operation| operation.schema_version() == Some(CURRENT_MANAGED_GENERATION))
        else {
            return Ok(Ok(None));
        };
        let topology = self.topology()?;
        let graph = operation.graph()?;
        for node in &graph.actions {
            let Some(action) = operation.file_action(&node.id)? else {
                continue;
            };
            if !matches!(
                action.status(),
                ActionStatus::Running | ActionStatus::Uncertain
            ) || action.kind() != ActionKind::ReplaceOwnership
            {
                continue;
            }
            let update = action
                .known_state_update_after_success()
                .map_err(|_| invalid("invalid recorded ownership update"))?;
            let old_id = match &update {
                RecordedKnownStateUpdate::ReplaceIdentity { old_resource, .. } => {
                    old_resource.resource_id()
                }
                RecordedKnownStateUpdate::ReplaceDirectoryIdentity { old_resource, .. } => {
                    old_resource.resource_id()
                }
                _ => continue,
            };
            let new_id = action.resource_id();
            if !references(&topology, old_id) {
                continue;
            }
            let blocked = |reason| diagnostic(operation.id(), &node.id, old_id, new_id, reason);
            let Ok(projected) = topology.transition(&node.topology_authority, &node.topology_delta)
            else {
                return Ok(Err(blocked(
                    "the recorded topology delta lacks its exact live premise",
                )));
            };
            if !references(&projected, old_id) {
                continue;
            }
            if action.state_only_handoff_old_id() != Some(old_id) {
                return Ok(Err(blocked("the recorded handoff is not state-only")));
            }
            if operation.action_summaries()?.iter().any(|summary| {
                summary.id != node.id
                    && matches!(
                        summary.status,
                        TaskActionStatusRecord::Running | TaskActionStatusRecord::Uncertain
                    )
            }) || self
                .manual_resolutions
                .iter()
                .any(|audit| audit.operation_id == operation.id())
            {
                return Ok(Err(blocked(
                    "another unresolved action or an audit requires the original active operation",
                )));
            }
            if self.resources.contains_key(new_id.as_str())
                || apply_file_known_update(self.file_known()?, update.clone()).is_err()
            {
                return Ok(Err(blocked(
                    "the recorded old Known effect or absent new Known identity could not be proved",
                )));
            }
            let Some(topology) = ownership_substitution(&topology, &graph, node, old_id) else {
                return Ok(Err(blocked(
                    "the recorded stage or dependency does not prove an exact append-only handoff",
                )));
            };
            return Ok(Ok(Some(OwnershipRecovery {
                operation_id: operation.id().to_owned(),
                action_id: node.id.clone(),
                old_id: old_id.clone(),
                action,
                topology,
                update,
            })));
        }
        Ok(Ok(None))
    }

    pub(crate) fn close_recovered_ownership(
        &mut self,
        recovery: OwnershipRecovery,
    ) -> Result<(), TaskDocumentError> {
        let operation = self
            .operation()
            .ok_or_else(|| invalid("ownership recovery operation is absent"))?;
        if operation.id() != recovery.operation_id
            || operation.file_action(&recovery.action_id)?.as_ref() != Some(&recovery.action)
        {
            return Err(invalid("ownership recovery record has changed"));
        }
        let new_id = recovery.action.resource_id();
        let known = apply_file_known_update(self.file_known()?, recovery.update)?;
        let final_effect = known
            .get_variant(new_id)
            .ok_or_else(|| invalid("recovered ownership update is absent"))?;
        let final_effect = PersistedKnownResource::from_known(final_effect)
            .map_err(|_| invalid("cannot encode recovered ownership"))?;
        self.resources.remove(recovery.old_id.as_str());
        if self
            .resources
            .insert(
                new_id.as_str().to_owned(),
                ResourceMember::File(final_effect),
            )
            .is_some()
        {
            return Err(invalid(
                "recovered ownership would overwrite another resource",
            ));
        }
        self.applied_lifecycle_topology = PersistedTopology::from_topology(&recovery.topology);
        self.active_operation = None;
        Ok(())
    }
}

fn references(topology: &AppliedLifecycleTopology, id: &FullyQualifiedResourceId) -> bool {
    topology
        .current_direct()
        .iter()
        .chain(topology.historical_direct())
        .any(|edge| &edge.from == id || &edge.to == id)
        || topology
            .current_barriers()
            .iter()
            .chain(topology.historical_barriers())
            .any(|barrier| barrier.members.contains(id))
}

fn ownership_substitution(
    topology: &AppliedLifecycleTopology,
    graph: &PlannedActionGraph,
    node: &GraphAction,
    old_id: &FullyQualifiedResourceId,
) -> Option<AppliedLifecycleTopology> {
    let delta = &node.topology_delta;
    let (advance, current) = match (
        delta.advance_current_barriers.as_slice(),
        delta.advance_historical_barriers.as_slice(),
    ) {
        ([advance], []) => (advance, true),
        ([], [advance]) => (advance, false),
        _ => return None,
    };
    let mut exact_delta = TopologyDelta::default();
    let mut exact_authority = TopologyAuthority::default();
    if current {
        exact_delta.advance_current_barriers.push(advance.clone());
        exact_authority
            .current_barriers
            .push(advance.before.clone());
    } else {
        exact_delta
            .advance_historical_barriers
            .push(advance.clone());
        exact_authority
            .historical_barriers
            .push(advance.before.clone());
    }
    let new_id = &node.resource_id;
    let mut members = advance.before.members.clone();
    members.push(new_id.clone());
    members.sort();
    if exact_delta != *delta
        || exact_authority != node.topology_authority
        || advance.before.after != advance.after.after
        || advance.after.members != members
        || !graph
            .barriers
            .iter()
            .any(|barrier| barrier.id == advance.before.id && barrier.output.contains(&node.id))
    {
        return None;
    }

    let replacement =
        TopologyBarrierReplacement::substitute(advance.before.clone(), old_id, new_id).ok()?;
    let mut substitution = TopologyDelta::default();
    if current {
        substitution.replace_current_barriers.push(replacement);
    } else {
        substitution.replace_historical_barriers.push(replacement);
    }
    let next = topology.transition(&exact_authority, &substitution).ok()?;
    (!references(&next, old_id)).then_some(next)
}
