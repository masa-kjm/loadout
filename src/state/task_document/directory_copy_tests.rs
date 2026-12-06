use std::path::PathBuf;

use serde_json::Value;

use super::*;
use crate::domain::directory_copy::{
    DirectoryCopyAction, DirectoryCopyDefinition, DirectoryCopyTemporary, TreeEntry, TreeEntryKind,
    TreeManifest,
};
use crate::domain::hashes::directory_copy_definition_hash;
use crate::domain::known::{
    AppliedBarrier, AppliedDirectEdge, KnownFileLink, StaleTopologySnapshot,
};
use crate::domain::paths::ResolvedPath;
use crate::domain::plan::{GraphAction, GraphBarrier};
use crate::state::directory_copy::TemporaryCleanupGuard;
use crate::state::repository::{
    MigrationPublicationFault, fail_migration_publication_at_for_test, new_operation_id,
};

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "loadout-tree-state-{}",
            new_operation_id().as_str()
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn path(&self, name: &str) -> ResolvedPath {
        ResolvedPath::new(self.0.join(name)).unwrap()
    }

    fn known(&self, source: &str, entry: &str) -> KnownDirectoryCopy {
        let definition =
            DirectoryCopyDefinition::new(self.path(source), self.path("target")).unwrap();
        KnownDirectoryCopy {
            resource_id: FullyQualifiedResourceId::parse("base/tree").unwrap(),
            definition_hash: directory_copy_definition_hash(&definition).unwrap(),
            definition,
            applied_tree: TreeManifest::from_observed_entries(vec![
                TreeEntry {
                    path: vec![],
                    kind: TreeEntryKind::Directory,
                },
                TreeEntry {
                    path: vec![entry.into()],
                    kind: TreeEntryKind::Directory,
                },
            ])
            .unwrap(),
        }
    }

    fn operation(
        &self,
        old: Option<KnownDirectoryCopy>,
        final_effect: &KnownDirectoryCopy,
        topology: bool,
    ) -> TaskOperationDocument {
        let resource_id = final_effect.resource_id.clone();
        let barrier = AppliedBarrier {
            id: "stage/base/setup".into(),
            members: vec![resource_id.clone()],
            after: vec![],
            origin: "stage",
        };
        let (topology_authority, topology_delta, barriers) = if topology {
            (
                TopologyAuthority {
                    current_barriers: vec![barrier.clone()],
                    ..Default::default()
                },
                TopologyDelta {
                    add_current_barriers: vec![barrier],
                    ..Default::default()
                },
                vec![GraphBarrier {
                    id: "stage/base/setup".into(),
                    after: vec![],
                    input: vec![],
                    output: vec!["tree".into()],
                    provenance: vec!["base/tree".into()],
                }],
            )
        } else {
            Default::default()
        };
        let graph = PlannedActionGraph {
            actions: vec![GraphAction {
                id: "tree".into(),
                resource_id,
                role: ActionRole::CurrentCreate,
                topology_authority,
                topology_delta,
            }],
            barriers,
            schedule: vec!["tree".into()],
            ..Default::default()
        };
        let temporary = DirectoryCopyTemporary {
            path: self.path("temporary"),
            fingerprint: final_effect.applied_tree.fingerprint().clone(),
        };
        let wire = PersistedDirectoryCopyAction::new(
            &DirectoryCopyAction::Create {
                old,
                final_effect: final_effect.clone(),
            },
            Some(&temporary),
        )
        .unwrap();
        TaskOperationDocument::new_directory_copy(
            "operation".into(),
            format!("sha256:{}", "0".repeat(64)),
            BTreeMap::from([("tree".into(), wire)]),
            BTreeMap::new(),
            BTreeMap::new(),
            &graph,
        )
        .unwrap()
    }

    fn reopen(&self) -> TaskStateDocument {
        let bytes = std::fs::read(self.0.join("state/state.json")).unwrap();
        TaskStateDocument::decode_directory_copy(&bytes, &self.0.join("state")).unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn verified_directory_copy_commits_only_its_recorded_known_and_topology() {
    use DirectoryCopyTransition::*;
    let fixture = Fixture::new();
    let final_effect = fixture.known("source", "new");
    let mut locked = TaskLockedDocument::open_directory_copy(fixture.path("state")).unwrap();
    locked
        .begin_directory_copy_operation(fixture.operation(None, &final_effect, true))
        .unwrap();

    let initial = fixture.reopen().snapshot_bytes().unwrap();
    assert!(
        locked
            .record_directory_copy_progress("tree", Staged)
            .is_err()
    );
    assert_eq!(fixture.reopen().snapshot_bytes().unwrap(), initial);
    for event in [
        Running,
        Staged,
        PublicationAttempted,
        ArmGuard,
        PublicationVerified,
    ] {
        locked
            .record_directory_copy_progress("tree", event)
            .unwrap();
    }

    let recorded = fixture.reopen();
    assert!(recorded.directory_copy_known().unwrap().is_empty());
    assert!(recorded.topology().unwrap().current_barriers().is_empty());
    {
        let _fault = fail_migration_publication_at_for_test(MigrationPublicationFault::Replace);
        assert!(
            locked
                .record_directory_copy_progress("tree", Succeeded)
                .is_err()
        );
    }
    assert_eq!(
        fixture.reopen().snapshot_bytes().unwrap(),
        recorded.snapshot_bytes().unwrap()
    );
    drop(locked);
    let mut locked = TaskLockedDocument::open_directory_copy(fixture.path("state")).unwrap();
    assert!(
        locked
            .record_directory_copy_progress("tree", ClearGuard)
            .is_err()
    );
    locked
        .record_directory_copy_progress("tree", RecoveredSucceeded)
        .unwrap();

    let recorded = fixture.reopen();
    assert_eq!(recorded.directory_copy_known().unwrap(), [final_effect]);
    assert_eq!(
        recorded.topology().unwrap().current_barriers()[0].id,
        "stage/base/setup"
    );
    assert!(recorded.operation().unwrap().all_actions_terminal());

    locked
        .transition(TaskStateDocument::close_operation)
        .unwrap();
    assert!(fixture.reopen().operation().is_none());
}

#[test]
fn failed_missing_target_create_preserves_old_known_and_durable_guard() {
    use DirectoryCopyTransition::*;
    let fixture = Fixture::new();
    let old = fixture.known("old-source", "old");
    let final_effect = fixture.known("new-source", "new");
    let mut locked = TaskLockedDocument::open_directory_copy(fixture.path("state")).unwrap();
    locked
        .transition(|state| {
            state.resources.insert(
                old.resource_id.as_str().into(),
                ResourceMember::DirectoryCopy(encode_directory_copy_known(&old)?),
            );
            Ok(())
        })
        .unwrap();
    assert!(
        locked
            .begin_directory_copy_operation(fixture.operation(None, &final_effect, false))
            .is_err()
    );
    assert!(fixture.reopen().operation().is_none());

    locked
        .begin_directory_copy_operation(fixture.operation(Some(old.clone()), &final_effect, false))
        .unwrap();
    for event in [Running, Staged] {
        locked
            .record_directory_copy_progress("tree", event)
            .unwrap();
    }
    {
        let _fault = fail_migration_publication_at_for_test(MigrationPublicationFault::Replace);
        assert!(
            locked
                .record_directory_copy_progress("tree", ArmGuard)
                .is_err()
        );
    }
    let recorded = |fixture: &Fixture| {
        fixture
            .reopen()
            .operation()
            .unwrap()
            .directory_copy_action("tree")
            .unwrap()
            .unwrap()
    };
    assert_eq!(
        recorded(&fixture).progress().temporary_cleanup_guard,
        Some(TemporaryCleanupGuard::Clear)
    );
    locked
        .record_directory_copy_progress("tree", ArmGuard)
        .unwrap();
    {
        let _fault = fail_migration_publication_at_for_test(MigrationPublicationFault::Replace);
        assert!(
            locked
                .record_directory_copy_progress("tree", BlockGuard)
                .is_err()
        );
    }
    let armed = recorded(&fixture);
    assert_eq!(armed.status(), ActionStatus::Running);
    assert_eq!(
        armed.progress().temporary_cleanup_guard,
        Some(TemporaryCleanupGuard::Checking)
    );
    locked
        .record_directory_copy_progress("tree", BlockGuard)
        .unwrap();
    let blocked = recorded(&fixture);
    assert_eq!(blocked.status(), ActionStatus::Uncertain);
    assert_eq!(
        blocked.progress().temporary_cleanup_guard,
        Some(TemporaryCleanupGuard::Blocked)
    );
    for event in [ClearGuard, PublicationAttempted, Succeeded, Failed] {
        assert!(
            locked
                .record_directory_copy_progress("tree", event)
                .is_err()
        );
    }
    locked
        .record_directory_copy_progress("tree", RecoveredFailed)
        .unwrap();
    let failed = recorded(&fixture);
    assert_eq!(failed.status(), ActionStatus::Failed);
    assert_eq!(failed.progress(), blocked.progress());
    assert_eq!(fixture.reopen().directory_copy_known().unwrap(), [old]);
}

#[test]
fn decoder_rejects_overlapping_known_and_recorded_temporary_claims() {
    let fixture = Fixture::new();
    let tree = fixture.known("source", "new");
    let mut state = TaskStateDocument::empty_generation(DIRECTORY_COPY_STATE_SCHEMA);
    let file_member = |path: &str| {
        let file = crate::domain::file_link::ResolvedFileLink::new(
            FullyQualifiedResourceId::parse("base/link").unwrap(),
            fixture.path("file-source"),
            fixture.path(path),
        )
        .unwrap();
        ResourceMember::File(
            PersistedKnownResource::from_known(&crate::domain::known::KnownResource::FileLink(
                KnownFileLink::from_resolved(&file),
            ))
            .unwrap(),
        )
    };
    state.resources.insert(
        tree.resource_id.as_str().into(),
        ResourceMember::DirectoryCopy(encode_directory_copy_known(&tree).unwrap()),
    );
    for (path, valid) in [("target/child", false), ("unrelated", true)] {
        state
            .resources
            .insert("base/link".into(), file_member(path));
        assert_eq!(
            TaskStateDocument::decode_directory_copy(&state.snapshot_bytes().unwrap(), &fixture.0,)
                .is_ok(),
            valid
        );
    }

    state.resources.remove(tree.resource_id.as_str());
    state
        .set_operation(fixture.operation(None, &tree, false))
        .unwrap();
    state
        .resources
        .insert("base/link".into(), file_member("temporary/child"));
    let bytes = state.snapshot_bytes().unwrap();
    let error = TaskStateDocument::decode_directory_copy(&bytes, &fixture.0).unwrap_err();
    assert!(error.to_string().contains("path claims overlap"));

    let mut wire: Value = serde_json::from_slice(&bytes).unwrap();
    wire["active_operation"]["actions"]["tree"]["status"] = Value::String("succeeded".into());
    assert!(
        TaskStateDocument::decode_directory_copy(&serde_json::to_vec(&wire).unwrap(), &fixture.0,)
            .is_err()
    );
}

#[test]
fn candidate_requires_the_exact_stale_topology_before_recording_withdrawal() {
    let fixture = Fixture::new();
    let tree = fixture.known("source", "old");
    let link_id = FullyQualifiedResourceId::parse("base/link").unwrap();
    let link = crate::domain::file_link::ResolvedFileLink::new(
        link_id.clone(),
        fixture.path("file-source"),
        fixture.path("file-target"),
    )
    .unwrap();
    let edge = AppliedDirectEdge {
        from: link_id.clone(),
        to: tree.resource_id.clone(),
        origin: "depends_on",
    };
    let wire = PersistedDirectoryCopyAction::new(&DirectoryCopyAction::Remove(tree.clone()), None)
        .unwrap();
    let graph = PlannedActionGraph {
        actions: vec![GraphAction {
            id: "tree".into(),
            resource_id: tree.resource_id.clone(),
            role: ActionRole::StaleRemove,
            topology_authority: TopologyAuthority {
                current_direct: vec![edge.clone()],
                ..Default::default()
            },
            topology_delta: TopologyDelta {
                remove_current_direct: vec![edge.clone()],
                ..Default::default()
            },
        }],
        schedule: vec!["tree".into()],
        stale_topology_snapshot: StaleTopologySnapshot {
            current_direct: vec![edge.clone()],
            ..Default::default()
        },
        ..Default::default()
    };
    let operation = TaskOperationDocument::new_directory_copy(
        "withdraw".into(),
        format!("sha256:{}", "0".repeat(64)),
        BTreeMap::from([("tree".into(), wire)]),
        BTreeMap::new(),
        BTreeMap::new(),
        &graph,
    )
    .unwrap();
    let mut locked = TaskLockedDocument::open_directory_copy(fixture.path("state")).unwrap();
    locked
        .transition(|state| {
            state.resources.insert(
                tree.resource_id.as_str().into(),
                ResourceMember::DirectoryCopy(encode_directory_copy_known(&tree)?),
            );
            state.resources.insert(
                link_id.as_str().into(),
                ResourceMember::File(
                    PersistedKnownResource::from_known(
                        &crate::domain::known::KnownResource::FileLink(
                            KnownFileLink::from_resolved(&link),
                        ),
                    )
                    .unwrap(),
                ),
            );
            Ok(())
        })
        .unwrap();
    let result = locked.begin_directory_copy_operation(operation.clone());
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("pre-operation topology")
    );
    assert!(fixture.reopen().operation().is_none());
    locked
        .transition(|state| {
            state.applied_lifecycle_topology = PersistedTopology::from_topology(
                &AppliedLifecycleTopology::try_new(vec![edge], vec![], vec![], vec![]).unwrap(),
            );
            Ok(())
        })
        .unwrap();
    locked.begin_directory_copy_operation(operation).unwrap();
    drop(locked);
    let mut locked = TaskLockedDocument::open_directory_copy(fixture.path("state")).unwrap();
    assert!(
        locked
            .record_directory_copy_progress("tree", DirectoryCopyTransition::Running)
            .is_err()
    );
    locked.recover_unstarted_directory_copy("tree").unwrap();
    let document = fixture.reopen();
    let action = document
        .operation()
        .unwrap()
        .directory_copy_action("tree")
        .unwrap()
        .unwrap();
    assert_eq!(action.status(), ActionStatus::Failed);
    assert!(!action.progress().removal_started);
    assert_eq!(document.directory_copy_known().unwrap(), [tree]);
    assert_eq!(document.topology().unwrap().current_direct().len(), 1);
}

#[test]
fn withdrawal_preserves_the_other_members_of_a_shared_barrier() {
    use DirectoryCopyTransition::*;
    let fixture = Fixture::new();
    let tree = fixture.known("source", "old");
    let link_id = FullyQualifiedResourceId::parse("base/link").unwrap();
    let link = crate::domain::file_link::ResolvedFileLink::new(
        link_id.clone(),
        fixture.path("file-source"),
        fixture.path("file-target"),
    )
    .unwrap();
    let barrier = AppliedBarrier {
        id: "stage/base/setup".into(),
        members: vec![link_id.clone(), tree.resource_id.clone()],
        after: vec![],
        origin: "stage",
    };
    let graph = PlannedActionGraph {
        actions: vec![GraphAction {
            id: "tree".into(),
            resource_id: tree.resource_id.clone(),
            role: ActionRole::StaleRemove,
            topology_authority: TopologyAuthority {
                current_barriers: vec![barrier.clone()],
                ..Default::default()
            },
            topology_delta: TopologyDelta {
                remove_current_barriers: vec![barrier.clone()],
                ..Default::default()
            },
        }],
        schedule: vec!["tree".into()],
        stale_topology_snapshot: StaleTopologySnapshot {
            current_barriers: vec![barrier.clone()],
            ..Default::default()
        },
        ..Default::default()
    };
    let wire = PersistedDirectoryCopyAction::new(&DirectoryCopyAction::Remove(tree.clone()), None)
        .unwrap();
    let operation = TaskOperationDocument::new_directory_copy(
        "withdraw".into(),
        format!("sha256:{}", "0".repeat(64)),
        BTreeMap::from([("tree".into(), wire)]),
        BTreeMap::new(),
        BTreeMap::new(),
        &graph,
    )
    .unwrap();
    let mut locked = TaskLockedDocument::open_directory_copy(fixture.path("state")).unwrap();
    locked
        .transition(|state| {
            state.resources.insert(
                tree.resource_id.as_str().into(),
                ResourceMember::DirectoryCopy(encode_directory_copy_known(&tree)?),
            );
            state.resources.insert(
                link_id.as_str().into(),
                ResourceMember::File(
                    PersistedKnownResource::from_known(
                        &crate::domain::known::KnownResource::FileLink(
                            KnownFileLink::from_resolved(&link),
                        ),
                    )
                    .unwrap(),
                ),
            );
            state.applied_lifecycle_topology = PersistedTopology::from_topology(
                &AppliedLifecycleTopology::try_new(vec![], vec![], vec![barrier], vec![]).unwrap(),
            );
            Ok(())
        })
        .unwrap();
    let snapshot = fixture.reopen().snapshot_bytes().unwrap();
    let mut forged = locked.document().clone();
    forged.set_operation(operation.clone()).unwrap();
    assert!(
        TaskStateDocument::decode_directory_copy(
            &forged.snapshot_bytes().unwrap(),
            fixture.path("state").as_path(),
        )
        .is_err()
    );
    assert!(
        locked
            .begin_directory_copy_operation(operation.clone())
            .is_err()
    );
    assert_eq!(fixture.reopen().snapshot_bytes().unwrap(), snapshot);
    let mut graph = operation.graph().unwrap();
    let before = graph.actions[0]
        .topology_delta
        .remove_current_barriers
        .pop()
        .unwrap();
    let mut after = before.clone();
    after.members.retain(|member| member != &tree.resource_id);
    graph.actions[0]
        .topology_delta
        .replace_current_barriers
        .push(TopologyBarrierReplacement::new(before, after.clone()).unwrap());
    let mut operation = operation;
    operation.graph = PersistedOperationGraph::from_graph(&graph);
    locked.begin_directory_copy_operation(operation).unwrap();
    for event in [Running, RemovalStarted, Succeeded] {
        locked
            .record_directory_copy_progress("tree", event)
            .unwrap();
    }
    let state = fixture.reopen();
    assert_eq!(state.topology().unwrap().current_barriers(), [after]);
    assert!(state.directory_copy_known().unwrap().is_empty());
    assert_eq!(state.file_known().unwrap().resources().count(), 1);
}

#[test]
fn inherited_predecessor_requires_a_graph_dependency_and_prior_success() {
    assert_phase_predecessor_requires_a_graph_dependency_and_prior_success(
        PhasePredecessor::Inherited,
    );
}

#[test]
fn added_predecessor_requires_a_graph_dependency_and_prior_success() {
    assert_phase_predecessor_requires_a_graph_dependency_and_prior_success(PhasePredecessor::Added);
}

#[test]
fn empty_graph_phase_cannot_hide_a_recorded_member_with_a_current_action() {
    assert_phase_predecessor_requires_a_graph_dependency_and_prior_success(
        PhasePredecessor::AddedWithCurrentMember,
    );
}

#[derive(Clone, Copy, PartialEq)]
enum PhasePredecessor {
    Inherited,
    Added,
    AddedWithCurrentMember,
}

fn assert_phase_predecessor_requires_a_graph_dependency_and_prior_success(
    requirement: PhasePredecessor,
) {
    use crate::domain::known::TopologyBarrierAdvance;
    use DirectoryCopyTransition::*;
    let added = requirement != PhasePredecessor::Inherited;
    let recorded_current_member = requirement == PhasePredecessor::AddedWithCurrentMember;
    let fixture = Fixture::new();
    let early_id = FullyQualifiedResourceId::parse("base/early").unwrap();
    let late_id = FullyQualifiedResourceId::parse("base/late").unwrap();
    let file_effect = |id: &FullyQualifiedResourceId| {
        crate::domain::file_link::ResolvedFileLink::new(
            id.clone(),
            fixture.path(&format!("{id}-source")),
            fixture.path(&format!("{id}-target")),
        )
        .unwrap()
    };
    let early = file_effect(&early_id);
    let late = file_effect(&late_id);
    let early_final = crate::domain::file_link::ResolvedFileLink::new(
        early_id.clone(),
        fixture.path("new-file-source"),
        early.target_path().clone(),
    )
    .unwrap();
    let early_known = KnownFileLink::from_resolved(&early);
    let late_known = KnownFileLink::from_resolved(&late);
    let tree = fixture.known("source", "new");
    let mut operation = fixture.operation(None, &tree, false);
    let prior = AppliedBarrier {
        id: "stage/base/early".into(),
        members: vec![early_id.clone()],
        after: vec![],
        origin: "stage",
    };
    let before = AppliedBarrier {
        id: "stage/base/late".into(),
        members: vec![late_id.clone()],
        after: if added {
            vec![]
        } else {
            vec!["stage/base/middle".into()]
        },
        origin: "stage",
    };
    let middle = AppliedBarrier {
        id: "stage/base/middle".into(),
        members: vec![if recorded_current_member {
            early_id.clone()
        } else {
            late_id.clone()
        }],
        after: if recorded_current_member {
            vec![]
        } else {
            vec![prior.id.clone()]
        },
        origin: "stage",
    };
    let mut after = before.clone();
    after.members.push(tree.resource_id.clone());
    if added {
        after.after.push(middle.id.clone());
    }
    let mut graph = operation.graph().unwrap();
    graph.actions[0]
        .topology_authority
        .current_barriers
        .push(before.clone());
    graph.actions[0]
        .topology_delta
        .advance_current_barriers
        .push(TopologyBarrierAdvance::new(before.clone(), after).unwrap());
    graph.actions.insert(
        0,
        GraphAction {
            id: "early".into(),
            resource_id: early_id,
            role: ActionRole::CurrentChange,
            topology_authority: Default::default(),
            topology_delta: Default::default(),
        },
    );
    graph.barriers.push(GraphBarrier {
        id: before.id.clone(),
        after: vec![],
        input: vec![],
        output: vec!["tree".into()],
        provenance: vec![tree.resource_id.as_str().into()],
    });
    graph.schedule.insert(0, "early".into());
    operation.graph = PersistedOperationGraph::from_graph(&graph);
    operation.schedule = graph.schedule;
    let files = crate::domain::known::KnownState::new([
        crate::domain::known::KnownResource::FileLink(early_known.clone()),
        crate::domain::known::KnownResource::FileLink(late_known.clone()),
    ])
    .unwrap();
    let file = crate::state::repository::build_file_records_for_task(
        &files,
        &[(
            "early".into(),
            crate::domain::plan::PlannedAction::replace_link(early_final, early_known.clone())
                .unwrap()
                .into(),
        )],
    )
    .unwrap()
    .remove("early")
    .unwrap();
    operation.actions.insert(
        "early".into(),
        RecordedMember::File(Box::new(
            PersistedRecordedAction::from_action(&file).unwrap(),
        )),
    );
    let mut locked = TaskLockedDocument::open_directory_copy(fixture.path("state")).unwrap();
    locked
        .transition(|state| {
            for entry in files.resources() {
                state.resources.insert(
                    entry.resource_id().as_str().into(),
                    ResourceMember::File(PersistedKnownResource::from_known(entry).unwrap()),
                );
            }
            state.applied_lifecycle_topology = PersistedTopology::from_topology(
                &AppliedLifecycleTopology::try_new(
                    vec![],
                    vec![],
                    vec![prior, before],
                    vec![middle],
                )
                .unwrap(),
            );
            Ok(())
        })
        .unwrap();
    let snapshot = fixture.reopen().snapshot_bytes().unwrap();
    let mut forged = locked.document().clone();
    forged.set_operation(operation.clone()).unwrap();
    let events = [
        Running,
        Staged,
        PublicationAttempted,
        ArmGuard,
        PublicationVerified,
        Succeeded,
    ];
    for event in events {
        forged.transition_directory_copy("tree", event).unwrap();
    }
    assert!(
        TaskStateDocument::decode_directory_copy(
            &forged.snapshot_bytes().unwrap(),
            fixture.path("state").as_path(),
        )
        .is_err()
    );
    assert!(
        locked
            .begin_directory_copy_operation(operation.clone())
            .is_err()
    );
    assert_eq!(fixture.reopen().snapshot_bytes().unwrap(), snapshot);

    let mut graph = operation.graph().unwrap();
    if added {
        graph.barriers[0].after.push("stage/base/middle".into());
        graph.barriers.push(GraphBarrier {
            id: "stage/base/middle".into(),
            after: vec![],
            input: vec![],
            output: vec![],
            provenance: vec![],
        });

        let mut empty_phase = locked.document().clone();
        let mut empty_phase_operation = operation.clone();
        empty_phase_operation.graph = PersistedOperationGraph::from_graph(&graph);
        empty_phase
            .set_operation(empty_phase_operation.clone())
            .unwrap();
        for event in events {
            empty_phase
                .transition_directory_copy("tree", event)
                .unwrap();
        }
        let decoded = TaskStateDocument::decode_directory_copy(
            &empty_phase.snapshot_bytes().unwrap(),
            fixture.path("state").as_path(),
        );
        if recorded_current_member {
            assert!(decoded.is_err());
            let mut overlapping_id = empty_phase_operation.clone();
            let same_id = "stage/base/middle".to_owned();
            let file = overlapping_id.actions.remove("early").unwrap();
            overlapping_id.actions.insert(same_id.clone(), file);
            let mut overlapping_graph = graph.clone();
            overlapping_graph.actions[0].id = same_id.clone();
            overlapping_graph.schedule[0] = same_id;
            overlapping_id.schedule = overlapping_graph.schedule.clone();
            overlapping_id.graph = PersistedOperationGraph::from_graph(&overlapping_graph);
            assert!(
                locked
                    .begin_directory_copy_operation(overlapping_id)
                    .is_err()
            );
            let mut reversed = empty_phase_operation.clone();
            let mut reversed_graph = graph.clone();
            reversed_graph.barriers[1].input.push("early".into());
            reversed_graph.schedule.reverse();
            reversed.schedule = reversed_graph.schedule.clone();
            reversed.graph = PersistedOperationGraph::from_graph(&reversed_graph);
            assert!(locked.begin_directory_copy_operation(reversed).is_err());
            assert!(
                locked
                    .begin_directory_copy_operation(empty_phase_operation)
                    .is_err()
            );
            assert_eq!(fixture.reopen().snapshot_bytes().unwrap(), snapshot);
            graph.barriers[0].input.push("early".into());
        } else {
            // An unchanged phase can prove the relation without replaying its historical ancestors.
            assert_eq!(
                decoded
                    .unwrap()
                    .operation()
                    .unwrap()
                    .file_action("early")
                    .unwrap()
                    .unwrap()
                    .status(),
                ActionStatus::Pending,
            );
            graph.barriers[1].after.push("stage/base/early".into());
            graph.barriers.insert(
                0,
                GraphBarrier {
                    id: "stage/base/early".into(),
                    after: vec![],
                    input: vec![],
                    output: vec!["early".into()],
                    provenance: vec![],
                },
            );
        }
    } else {
        graph.barriers[0].input.push("early".into());
    }
    operation.graph = PersistedOperationGraph::from_graph(&graph);
    locked.begin_directory_copy_operation(operation).unwrap();
    let pending = fixture.reopen().snapshot_bytes().unwrap();
    assert!(
        locked
            .record_directory_copy_progress("tree", Running)
            .is_err()
    );
    assert_eq!(fixture.reopen().snapshot_bytes().unwrap(), pending);
    if recorded_current_member {
        let mut premature = locked.document().clone();
        for event in events {
            premature.transition_directory_copy("tree", event).unwrap();
        }
        assert!(
            TaskStateDocument::decode_directory_copy(
                &premature.snapshot_bytes().unwrap(),
                fixture.path("state").as_path(),
            )
            .is_err()
        );
    }

    locked
        .transition(|state| state.mark_file_running("early"))
        .unwrap();
    locked
        .transition(|state| state.commit_file_success("early"))
        .unwrap();
    for event in events {
        locked
            .record_directory_copy_progress("tree", event)
            .unwrap();
    }
    let state = fixture.reopen();
    assert_eq!(state.directory_copy_known().unwrap(), [tree]);
    assert_eq!(
        state.topology().unwrap().current_barriers()[1].after,
        ["stage/base/middle"]
    );
}
