use serde_json::{Value, json};

use super::*;
use crate::domain::hashes::{task_definition_hash, task_observe_hash};
use crate::domain::paths::ResolvedPath;
use crate::domain::plan::GraphDirectEdge;
use crate::domain::task::{
    ResolvedTask, TaskApply, TaskExecution, TaskProcess, TaskRemoval, TaskRun, TaskStdin,
};
use crate::state::task_artifact::{prepare_task_update_artifact, publish_task_artifact};
use crate::state::task_record::{TaskPostObservation, TaskVerifiedOutcome};

struct Fixture(std::path::PathBuf);

impl Fixture {
    fn new() -> Self {
        let id = crate::state::repository::new_operation_id();
        let path = std::env::temp_dir().join(format!("loadout-update-record-{}", id.as_str()));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn install(&self, locked: &mut TaskLockedDocument) -> TaskOperationDocument {
        let execution = TaskExecution {
            run: TaskRun::Process(TaskProcess {
                executable: "fixture".into(),
                arguments: Vec::new(),
            }),
            working_directory: self.0.to_str().unwrap().into(),
            inherit_env: Vec::new(),
            stdin: TaskStdin::Closed,
            timeout_seconds: Some(1),
        };
        let mut actions = BTreeMap::new();
        let mut graph = PlannedActionGraph::default();
        for (name, prerequisites) in [
            ("root/a", vec![]),
            ("root/b", vec!["root/a"]),
            ("root/c", vec!["root/a", "root/b"]),
            ("root/d", vec![]),
        ] {
            let id = FullyQualifiedResourceId::parse(name).unwrap();
            let task = ResolvedTask::new(
                id.clone(),
                None,
                execution.clone(),
                TaskApply {
                    execution: execution.clone(),
                    capture: None,
                },
                TaskRemoval::Persistent,
            );
            let observe = publish_task_artifact(&self.0, &task, &[]).unwrap();
            let update = prepare_task_update_artifact(&id, &execution, &[])
                .unwrap()
                .publish(&self.0)
                .unwrap();
            let definition_hash = task_definition_hash(&task);
            let effect = json!({
                "kind": "task",
                "environment_config": self.0.join("original.yaml"),
                "observe_hash": task_observe_hash(&task).as_str(),
                "observe": execution,
                "artifact": observe,
                "removal": {"kind": "persistent"},
                "managed_data": {},
                "origin": "execution"
            });
            let known = serde_json::from_value(json!({
                "definition_hash": definition_hash.as_str(),
                "effect": effect,
            }))
            .unwrap();
            locked
                .transition(|state| state.set_task_known(name, Some(known)))
                .unwrap();
            let condition = json!({
                "kind": "task_observation",
                "source": "old",
                "result": "satisfied",
            });
            let action = serde_json::from_value(json!({
                "kind": "update_task",
                "resource_id": name,
                "environment_config": self.0.join("selected.yaml"),
                "definition_hash": definition_hash.as_str(),
                "old_definition_hash": definition_hash.as_str(),
                "old_effect": effect,
                "artifact": observe,
                "update_artifact": update,
                "update_prerequisites": prerequisites,
                "execution": execution,
                "precondition": condition,
                "postcondition": condition,
                "launch_attempted": false,
                "verified_outcome": null,
                "status": "pending"
            }))
            .unwrap();
            actions.insert(name.into(), action);
            graph.actions.push(GraphAction {
                id: name.into(),
                resource_id: id,
                role: ActionRole::CurrentChange,
                topology_authority: TopologyAuthority::default(),
                topology_delta: TopologyDelta::default(),
            });
            graph.schedule.push(name.into());
        }
        graph.direct_edges = [("root/a", "root/b"), ("root/b", "root/c")]
            .into_iter()
            .map(|(from, to)| GraphDirectEdge {
                from: from.into(),
                to: to.into(),
                origin: "depends_on",
            })
            .collect();
        TaskOperationDocument::new(
            "update".into(),
            format!("sha256:{}", "0".repeat(64)),
            actions,
            graph,
        )
    }

    fn lock(&self) -> TaskLockedDocument {
        TaskLockedDocument::open(ResolvedPath::new(&self.0).unwrap()).unwrap()
    }

    fn decode(&self, value: &Value) -> Result<TaskStateDocument, TaskDocumentError> {
        TaskStateDocument::decode(&serde_json::to_vec(value).unwrap(), &self.0)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn start(locked: &mut TaskLockedDocument, id: &str) {
    locked
        .transition(|state| {
            let action = state.operation_mut().unwrap().task_action_mut(id).unwrap();
            action.mark_running().unwrap();
            action.mark_launch_attempted().unwrap();
            Ok(())
        })
        .unwrap();
}

#[test]
fn update_operation_rejects_invalid_material_and_leaves_known_exact() {
    let fixture = Fixture::new();
    let mut locked = fixture.lock();
    let operation = fixture.install(&mut locked);
    let before = serde_json::to_value(locked.document()).unwrap();
    locked
        .transition(|state| state.set_operation(operation))
        .unwrap();
    let recorded = serde_json::to_value(locked.document()).unwrap();
    assert_eq!(before["resources"], recorded["resources"]);
    assert_eq!(
        before["applied_lifecycle_topology"],
        recorded["applied_lifecycle_topology"],
    );
    assert!(fixture.decode(&recorded).is_ok());

    let mut bad_generation = recorded.clone();
    bad_generation["schema_version"] = json!(9);
    bad_generation["active_operation"]["schema_version"] = json!(9);
    assert!(
        TaskStateDocument::decode_schema_nine(
            &serde_json::to_vec(&bad_generation).unwrap(),
            &fixture.0,
        )
        .is_err()
    );

    for (field, value) in [
        ("status", json!("succeeded")),
        ("update_prerequisites", json!(["root/b"])),
        (
            "execution",
            recorded["resources"]["root/a"]["effect"]["observe"].clone(),
        ),
        ("launch_attempted", json!(true)),
        (
            "update_artifact",
            recorded["resources"]["root/a"]["effect"]["artifact"].clone(),
        ),
    ] {
        let mut malformed = recorded.clone();
        if field == "execution" {
            malformed["active_operation"]["actions"]["root/a"][field] = value;
            malformed["active_operation"]["actions"]["root/a"][field]["run"]["process"]["arguments"] =
                json!(["changed"]);
        } else {
            malformed["active_operation"]["actions"]["root/a"][field] = value;
        }
        assert!(fixture.decode(&malformed).is_err(), "accepted {field}");
    }

    drop(locked);
    let path = recorded["active_operation"]["actions"]["root/a"]["update_artifact"]["path"]
        .as_str()
        .unwrap();
    let manifest = fixture.0.join(path).join("manifest.json");
    std::fs::write(manifest, b"{}").unwrap();
    assert!(fixture.decode(&recorded).is_err());
}

#[test]
fn durable_update_success_and_keep_known_audit_survive_reopen_and_collection() {
    let fixture = Fixture::new();
    let mut locked = fixture.lock();
    let operation = fixture.install(&mut locked);
    let before = serde_json::to_value(locked.document()).unwrap();
    locked
        .transition(|state| state.set_operation(operation))
        .unwrap();
    assert_eq!(locked.collect_orphan_artifacts().unwrap(), 0);
    start(&mut locked, "root/a");
    locked
        .transition(|state| {
            let original = state.task_known("root/a").unwrap();
            let id = FullyQualifiedResourceId::parse("root/a").unwrap();
            let manifest = verified_manifest(&fixture.0, &id, &original.effect.artifact)?;
            let action = state
                .operation_mut()
                .unwrap()
                .task_action_mut("root/a")
                .unwrap();
            action
                .record_verified_outcome(
                    TaskVerifiedOutcome {
                        exit_code: 0,
                        post_observation: TaskPostObservation::Satisfied,
                        managed_data: BTreeMap::new(),
                    },
                    &manifest,
                )
                .unwrap();
            Ok(())
        })
        .unwrap();
    drop(locked);

    let mut locked = fixture.lock();
    assert!(
        locked
            .transition(|state| state.resolve_action(
                "update",
                "root/a",
                ResolutionChoice::KeepKnown,
                ResolutionObservation::Satisfied,
            ))
            .is_err()
    );
    locked
        .transition(|state| state.commit_task_success("root/a"))
        .unwrap();
    start(&mut locked, "root/b");
    for (choice, observation) in [
        (
            ResolutionChoice::ForgetKnown,
            ResolutionObservation::Satisfied,
        ),
        (
            ResolutionChoice::KeepKnown,
            ResolutionObservation::Unsatisfied,
        ),
    ] {
        assert!(
            locked
                .transition(|state| state.resolve_action("update", "root/b", choice, observation,))
                .is_err()
        );
    }
    locked
        .transition(|state| {
            state.resolve_action(
                "update",
                "root/b",
                ResolutionChoice::KeepKnown,
                ResolutionObservation::Satisfied,
            )
        })
        .unwrap();
    assert_eq!(locked.collect_orphan_artifacts().unwrap(), 4);
    drop(locked);

    let locked = fixture.lock();
    let after = serde_json::to_value(locked.document()).unwrap();
    assert_eq!(before["resources"], after["resources"]);
    assert_eq!(
        before["applied_lifecycle_topology"],
        after["applied_lifecycle_topology"]
    );
    assert_eq!(after["active_operation"], Value::Null);
    let audit = &after["manual_resolutions"][0];
    assert_eq!(audit["choice"], "keep-known");
    assert_eq!(
        audit["known_delta"]["before"],
        audit["known_delta"]["after"]
    );
    let snapshot = &audit["resolution_context"]["operation_after"];
    assert_eq!(snapshot["actions"]["root/a"]["status"], "succeeded");
    assert_eq!(snapshot["actions"]["root/b"]["status"], "resolved");
    assert_eq!(snapshot["skip_reasons"]["root/c"]["kind"], "dependency");
    assert_eq!(snapshot["skip_reasons"]["root/d"]["kind"], "global_abort");

    let mut edited = after;
    edited["manual_resolutions"][0]["choice"] = json!("forget-known");
    assert!(fixture.decode(&edited).is_err());
}

#[test]
fn failed_keep_known_publication_preserves_or_reports_the_committed_audit() {
    use crate::state::repository::{
        MigrationPublicationFault, fail_migration_publication_at_for_test,
    };

    let fixture = Fixture::new();
    let mut locked = fixture.lock();
    let operation = fixture.install(&mut locked);
    locked
        .transition(|state| state.set_operation(operation))
        .unwrap();
    start(&mut locked, "root/a");
    let before = locked.document().snapshot_bytes().unwrap();
    for fault in [
        MigrationPublicationFault::Replace,
        MigrationPublicationFault::TaskDirectoryFlush,
    ] {
        let guard = fail_migration_publication_at_for_test(fault);
        let result = locked.resolve(
            "update",
            "root/a",
            ResolutionChoice::KeepKnown,
            ResolutionObservation::Satisfied,
            &before,
            ("valid", "valid"),
        );
        drop(guard);
        let error = result.unwrap_err().to_string();
        if fault == MigrationPublicationFault::Replace {
            assert_eq!(locked.document().snapshot_bytes().unwrap(), before);
            drop(locked);
            locked = fixture.lock();
            assert_eq!(locked.document().snapshot_bytes().unwrap(), before);
        } else {
            assert!(
                error.contains("resolution and audit were published"),
                "{error}"
            );
            assert!(
                error.contains("durability could not be confirmed"),
                "{error}"
            );
        }
    }
    drop(locked);
    let locked = fixture.lock();
    let before: Value = serde_json::from_slice(&before).unwrap();
    let after = serde_json::to_value(locked.document()).unwrap();
    assert_eq!(after["active_operation"], Value::Null);
    assert_eq!(after["manual_resolutions"][0]["choice"], "keep-known");
    assert_eq!(before["resources"], after["resources"]);
    assert_eq!(
        before["applied_lifecycle_topology"],
        after["applied_lifecycle_topology"]
    );
}

#[test]
fn update_progress_faults_reopen_at_the_published_evidence_boundary() {
    use crate::state::repository::{
        MigrationPublicationFault::{Replace, TaskDirectoryFlush},
        fail_migration_publication_at_for_test,
    };

    let fixture = Fixture::new();
    let mut locked = fixture.lock();
    let operation = fixture.install(&mut locked);
    let before_known = serde_json::to_value(locked.document()).unwrap()["resources"].clone();
    locked
        .transition(|state| state.set_operation(operation))
        .unwrap();
    for (field, before, after) in [
        ("status", json!("pending"), json!("running")),
        ("launch_attempted", json!(false), json!(true)),
        (
            "verified_outcome",
            Value::Null,
            json!({"exit_code": 0, "post_observation": {"kind": "satisfied"}, "managed_data": {}}),
        ),
        ("status", json!("running"), json!("succeeded")),
    ] {
        for (fault, expected) in [(Replace, &before), (TaskDirectoryFlush, &after)] {
            let guard = fail_migration_publication_at_for_test(fault);
            let publication = locked.transition(|state| {
                let id = FullyQualifiedResourceId::parse("root/a").unwrap();
                let artifact = &state.task_known(id.as_str()).unwrap().effect.artifact;
                let manifest = verified_manifest(&fixture.0, &id, artifact)?;
                if after == json!("succeeded") {
                    return state.commit_task_success(id.as_str());
                }
                let action = state
                    .operation_mut()
                    .unwrap()
                    .task_action_mut(id.as_str())
                    .unwrap();
                match field {
                    "status" => action.mark_running(),
                    "launch_attempted" => action.mark_launch_attempted(),
                    "verified_outcome" => action.record_verified_outcome(
                        serde_json::from_value(after.clone()).unwrap(),
                        &manifest,
                    ),
                    _ => unreachable!(),
                }
                .map_err(|_| invalid("update progress was not valid at this checkpoint"))
            });
            drop(guard);
            assert!(publication.is_err());
            drop(locked);
            locked = fixture.lock();
            let state = serde_json::to_value(locked.document()).unwrap();
            assert_eq!(state["resources"], before_known);
            assert_eq!(
                state["active_operation"]["actions"]["root/a"][field],
                *expected
            );
        }
    }
    locked
        .transition(|state| {
            state
                .operation_mut()
                .unwrap()
                .recover_pending_task("root/b")
        })
        .unwrap();
    let state = serde_json::to_value(locked.document()).unwrap();
    let operation = &state["active_operation"];
    assert_eq!(operation["actions"]["root/a"]["status"], "succeeded");
    assert_eq!(operation["actions"]["root/b"]["status"], "failed");
    assert_eq!(
        operation["skip_reasons"]["root/c"],
        json!({"kind": "dependency", "blocking_action_id": "root/b"}),
    );
    assert_eq!(
        operation["skip_reasons"]["root/d"],
        json!({"kind": "global_abort", "initiating_action_id": "root/b"}),
    );
}
