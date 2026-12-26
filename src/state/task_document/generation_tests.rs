use std::path::PathBuf;

use serde_json::{Value, json};

use super::*;
use crate::domain::directory_copy::{
    DirectoryCopyAction, DirectoryCopyDefinition, DirectoryCopyTemporary, KnownDirectoryCopy,
    TreeEntry, TreeEntryKind, TreeManifest,
};
use crate::domain::hashes::{
    directory_copy_definition_hash, task_definition_hash, task_observe_hash,
};
use crate::domain::paths::ResolvedPath;
use crate::domain::plan::{GraphAction, GraphBarrier, GraphDirectEdge};
use crate::domain::task::{
    ResolvedTask, TaskApply, TaskExecution, TaskProcess, TaskRemoval, TaskRun, TaskStdin,
};
use crate::state::repository::new_operation_id;
use crate::state::task_artifact::publish_task_artifact;

struct Directory(PathBuf);

impl Directory {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "loadout-audit-generation-{}",
            new_operation_id().as_str()
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn running_operation(
    directory: &Path,
    operation_id: &str,
    resource_ids: &[&str],
    version: Option<u32>,
) -> TaskOperationDocument {
    let execution = TaskExecution {
        run: TaskRun::Process(TaskProcess {
            executable: "fixture".into(),
            arguments: Vec::new(),
        }),
        working_directory: directory.to_str().unwrap().into(),
        inherit_env: Vec::new(),
        stdin: TaskStdin::Closed,
        timeout_seconds: Some(1),
    };
    let mut actions = BTreeMap::new();
    let mut graph = PlannedActionGraph::default();
    for &id in resource_ids {
        let resource_id = FullyQualifiedResourceId::parse(id).unwrap();
        let task = ResolvedTask::new(
            resource_id.clone(),
            None,
            execution.clone(),
            TaskApply {
                execution: execution.clone(),
                capture: None,
            },
            TaskRemoval::Persistent,
        );
        let artifact = publish_task_artifact(directory, &task, &[]).unwrap();
        let environment_config = directory.join("config.yaml");
        let condition =
            |result| json!({"kind": "task_observation", "source": "desired", "result": result});
        let action = serde_json::from_value(json!({
            "kind": "run_task",
            "resource_id": id,
            "environment_config": environment_config,
            "definition_hash": task_definition_hash(&task).as_str(),
            "final_effect": {
                "kind": "task",
                "environment_config": environment_config,
                "observe_hash": task_observe_hash(&task).as_str(),
                "observe": execution,
                "artifact": artifact,
                "removal": {"kind": "persistent"}
            },
            "artifact": artifact,
            "execution": execution,
            "precondition": condition("unsatisfied"),
            "postcondition": condition("satisfied"),
            "launch_attempted": false,
            "verified_outcome": null,
            "status": "running"
        }))
        .unwrap();
        actions.insert(id.into(), action);
        graph.actions.push(GraphAction {
            id: id.into(),
            resource_id,
            role: ActionRole::CurrentCreate,
            topology_authority: TopologyAuthority::default(),
            topology_delta: TopologyDelta::default(),
        });
        graph.schedule.push(id.into());
    }
    let mut operation = TaskOperationDocument::new(
        operation_id.into(),
        format!("sha256:{}", "0".repeat(64)),
        actions,
        graph,
    );
    operation.schema_version = version;
    operation
}

fn adopted_known(action: &TaskActionRecord) -> TaskKnownMember {
    let final_effect = action.final_effect.as_ref().unwrap();
    TaskKnownMember {
        definition_hash: action.definition_hash.clone(),
        effect: TaskKnownEffect {
            kind: final_effect.kind,
            environment_config: final_effect.environment_config.clone(),
            observe_hash: final_effect.observe_hash.clone(),
            observe: Some(final_effect.observe.clone()),
            effect_key: final_effect.effect_key.clone(),
            artifact: final_effect.artifact.clone(),
            removal: final_effect.removal.clone(),
            managed_data: BTreeMap::new(),
            origin: TaskKnownOrigin::Adoption,
            resolution_id: None,
        },
    }
}

fn forget(document: &mut TaskStateDocument, operation_id: &str, resource_id: &str) {
    document
        .resolve_action_with_id(
            operation_id,
            resource_id,
            ResolutionChoice::ForgetKnown,
            ResolutionObservation::Unobserved,
            format!("{operation_id}/{resource_id}"),
        )
        .unwrap();
}

fn decode(wire: &Value, directory: &Path) -> Result<TaskStateDocument, TaskDocumentError> {
    TaskStateDocument::decode_directory_copy(&serde_json::to_vec(wire).unwrap(), directory)
}

fn strip_versions(context: &mut Value) {
    context
        .as_object_mut()
        .unwrap()
        .remove("operation_schema_version");
    for name in ["operation_before", "operation_after"] {
        context[name]
            .as_object_mut()
            .unwrap()
            .remove("schema_version");
    }
}

fn operation_with_predecessor_phase(
    directory: &Path,
    version: Option<u32>,
) -> TaskOperationDocument {
    let mut operation = running_operation(directory, "phase", &["root/a", "root/b"], version);
    operation.task_action_mut("root/b").unwrap().status = TaskActionStatusRecord::Pending;
    let mut graph = operation.graph().unwrap();
    graph.barriers = vec![
        GraphBarrier {
            id: "stage/root/a".into(),
            after: vec![],
            input: vec![],
            output: vec!["root/a".into()],
            provenance: vec![],
        },
        GraphBarrier {
            id: "stage/root/b".into(),
            after: vec!["stage/root/a".into()],
            input: vec![],
            output: vec!["root/b".into()],
            provenance: vec![],
        },
    ];
    operation.graph = PersistedOperationGraph::from_graph(&graph);
    operation
}

#[test]
fn legacy_phase_skip_audit_replays_unchanged_in_both_state_generations() {
    let directory = Directory::new();
    let mut document = TaskStateDocument::empty_generation(7);
    document
        .set_operation(operation_with_predecessor_phase(&directory.0, None))
        .unwrap();
    forget(&mut document, "phase", "root/a");
    let generated = serde_json::to_value(document).unwrap();
    let mut legacy = generated.clone();
    legacy["manual_resolutions"][0]["resolution_context"]["operation_after"]["skip_reasons"]["root/b"] =
        json!({"kind": "global_abort", "initiating_action_id": "root/a"});
    let reopened =
        TaskStateDocument::decode_schema_seven(&serde_json::to_vec(&legacy).unwrap(), &directory.0)
            .unwrap();
    assert_eq!(serde_json::to_value(reopened).unwrap(), legacy);
    assert_eq!(generated, legacy);

    legacy["schema_version"] = json!(8);
    let reopened = decode(&legacy, &directory.0).unwrap();
    assert_eq!(serde_json::to_value(reopened).unwrap(), legacy);

    let mut current = TaskStateDocument::empty_generation(8);
    current
        .set_operation(operation_with_predecessor_phase(&directory.0, Some(8)))
        .unwrap();
    forget(&mut current, "phase", "root/a");
    let mut current = serde_json::to_value(current).unwrap();
    let skip = &current["manual_resolutions"][0]["resolution_context"]["operation_after"]["skip_reasons"]
        ["root/b"];
    assert_eq!(
        skip,
        &json!({"kind": "dependency", "blocking_action_id": "root/a"})
    );
    assert!(decode(&current, &directory.0).is_ok());
    current["manual_resolutions"][0]["resolution_context"]["operation_after"]["skip_reasons"]["root/b"] =
        json!({"kind": "global_abort", "initiating_action_id": "root/a"});
    assert!(decode(&current, &directory.0).is_err());
}

#[test]
fn adjacent_migrations_preserve_known_topology_artifacts_and_audit_generations() {
    use crate::domain::file_link::ResolvedFileLink;
    use crate::domain::known::{AppliedBarrier, KnownFileLink, KnownResource};
    use crate::migration::{MigrationFacade, MigrationRequest};
    use crate::resolver::ResolverContext;

    let mut directory = Directory::new();
    directory.0 =
        ResolvedPath::from_platform_canonicalized(std::fs::canonicalize(&directory.0).unwrap())
            .unwrap()
            .into_path_buf();
    for name in ["state", "profiles", "home"] {
        std::fs::create_dir(directory.0.join(name)).unwrap();
    }
    let state = directory.0.join("state");
    let config = directory.0.join("config.yaml");
    std::fs::write(
        &config,
        "schema_version: 2\nprofile_discovery: { paths: [profiles] }\nstores: {}\n",
    )
    .unwrap();
    std::fs::write(
        directory.0.join("profiles/root.yaml"),
        "schema_version: 7\nid: root\nresources: {}\n",
    )
    .unwrap();
    let mut document = TaskStateDocument::empty_generation(7);
    let file_id = FullyQualifiedResourceId::parse("root/link").unwrap();
    let file = ResolvedFileLink::new(
        file_id.clone(),
        ResolvedPath::new(directory.0.join("absent-source")).unwrap(),
        ResolvedPath::new(directory.0.join("home").join("absent-target")).unwrap(),
    )
    .unwrap();
    let known = KnownResource::FileLink(KnownFileLink::from_resolved(&file));
    document.resources.insert(
        file_id.as_str().to_owned(),
        ResourceMember::File(PersistedKnownResource::from_known(&known).unwrap()),
    );
    document.applied_lifecycle_topology =
        PersistedTopology::from_topology(&AppliedLifecycleTopology::new(
            vec![],
            vec![],
            vec![AppliedBarrier {
                id: "stage/root/setup".into(),
                after: vec![],
                members: vec![file_id],
                origin: "stage",
            }],
            vec![],
        ));
    document
        .set_operation(running_operation(&state, "legacy", &["root/job"], None))
        .unwrap();
    let path = state.join("state.json");
    std::fs::write(&path, document.snapshot_bytes().unwrap()).unwrap();
    let context = ResolverContext::new(
        directory.0.join("home"),
        directory.0.join("runtime.yaml"),
        config,
        state.clone(),
    )
    .unwrap();
    let request = MigrationRequest::new(context.clone(), 8);
    assert!(
        MigrationFacade::present(&request)
            .unwrap_err()
            .to_string()
            .contains("active operation")
    );
    assert_eq!(
        std::fs::read(&path).unwrap(),
        document.snapshot_bytes().unwrap()
    );
    document
        .resolve_action_with_id(
            "legacy",
            "root/job",
            ResolutionChoice::Applied,
            ResolutionObservation::Satisfied,
            "legacy-audit".into(),
        )
        .unwrap();
    let mut expected = serde_json::to_value(&document).unwrap();
    let reference = expected["resources"]["root/job"]["effect"]["artifact"]["path"]
        .as_str()
        .unwrap();
    let artifact = state.join(reference).join("manifest.json");
    let artifact_bytes = std::fs::read(&artifact).unwrap();
    std::fs::write(&path, serde_json::to_vec(&expected).unwrap()).unwrap();
    let presentation = MigrationFacade::present(&request).unwrap();
    MigrationFacade::execute(request, &presentation).unwrap();
    expected["schema_version"] = json!(8);
    let actual: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(actual, expected);
    assert_eq!(std::fs::read(&artifact).unwrap(), artifact_bytes);

    let mut document = decode(&actual, &state).unwrap();
    document
        .set_operation(running_operation(
            &state,
            "schema-eight",
            &["root/eight"],
            Some(8),
        ))
        .unwrap();
    let schema_nine_request = MigrationRequest::new(context.clone(), 9);
    let active = document.snapshot_bytes().unwrap();
    std::fs::write(&path, &active).unwrap();
    assert!(
        MigrationFacade::present(&schema_nine_request)
            .unwrap_err()
            .to_string()
            .contains("active operation")
    );
    assert_eq!(std::fs::read(&path).unwrap(), active);

    forget(&mut document, "schema-eight", "root/eight");
    let mut expected = serde_json::to_value(&document).unwrap();
    std::fs::write(
        directory.0.join("profiles/ahead.yaml"),
        "schema_version: 9 # keep\nid: ahead\nresources: {}\n",
    )
    .unwrap();
    std::fs::write(&path, serde_json::to_vec(&expected).unwrap()).unwrap();
    let presentation = MigrationFacade::present(&schema_nine_request).unwrap();
    MigrationFacade::execute(schema_nine_request, &presentation).unwrap();
    expected["schema_version"] = json!(9);
    let actual = std::fs::read(&path).unwrap();
    let mut decoded = TaskStateDocument::decode_schema_nine(&actual, &state).unwrap();
    assert_eq!(serde_json::to_value(&decoded).unwrap(), expected);

    let candidate = running_operation(&state, "adoption-fixture", &["root/adopted"], Some(9));
    let adopted = adopted_known(candidate.task_action("root/adopted").unwrap());
    let adopted_artifact = state
        .join(&adopted.effect.artifact.path)
        .join("manifest.json");
    let adopted_artifact_bytes = std::fs::read(&adopted_artifact).unwrap();
    decoded
        .set_task_known("root/adopted", Some(adopted))
        .unwrap();

    // A new schema-9 audit joins the preserved schema-7 and schema-8 history.
    decoded
        .set_operation(running_operation(
            &state,
            "schema-nine",
            &["root/nine"],
            Some(9),
        ))
        .unwrap();
    let current_request = MigrationRequest::new(context, 10);
    let active = decoded.snapshot_bytes().unwrap();
    std::fs::write(&path, &active).unwrap();
    assert!(
        MigrationFacade::present(&current_request)
            .unwrap_err()
            .to_string()
            .contains("active operation")
    );
    assert_eq!(std::fs::read(&path).unwrap(), active);

    forget(&mut decoded, "schema-nine", "root/nine");
    let mut expected = serde_json::to_value(decoded).unwrap();
    std::fs::write(&path, serde_json::to_vec(&expected).unwrap()).unwrap();
    let presentation = MigrationFacade::present(&current_request).unwrap();
    MigrationFacade::execute(current_request, &presentation).unwrap();
    expected["schema_version"] = json!(10);
    let actual = std::fs::read(path).unwrap();
    let decoded = TaskStateDocument::decode(&actual, &state).unwrap();
    assert_eq!(serde_json::to_value(decoded).unwrap(), expected);
    assert_eq!(std::fs::read(artifact).unwrap(), artifact_bytes);
    assert_eq!(
        std::fs::read(adopted_artifact).unwrap(),
        adopted_artifact_bytes
    );
    assert_eq!(
        std::fs::read_to_string(directory.0.join("profiles/root.yaml")).unwrap(),
        "schema_version: 10\nid: root\nresources: {}\n"
    );
    assert_eq!(
        std::fs::read_to_string(directory.0.join("profiles/ahead.yaml")).unwrap(),
        "schema_version: 10 # keep\nid: ahead\nresources: {}\n"
    );
}

#[test]
fn active_task_recovery_classifies_and_validates_skips_by_operation_generation() {
    let directory = Directory::new();
    let legacy = json!({"kind": "global_abort", "initiating_action_id": "root/a"});
    let current = json!({"kind": "dependency", "blocking_action_id": "root/a"});
    for (generation, expected, rejected) in [(7, &legacy, &current), (8, &current, &legacy)] {
        let mut operation =
            operation_with_predecessor_phase(&directory.0, operation_schema_version(generation));
        operation.task_action_mut("root/a").unwrap().status = TaskActionStatusRecord::Failed;
        operation.recover_pending_task("root/b").unwrap();
        let mut document = TaskStateDocument::empty_generation(generation);
        document.set_operation(operation).unwrap();
        let mut wire = serde_json::to_value(document).unwrap();
        assert_eq!(
            wire["active_operation"]["skip_reasons"]["root/b"],
            *expected
        );
        let read = |wire: &Value| {
            TaskStateDocument::decode_generation(
                &serde_json::to_vec(wire).unwrap(),
                &directory.0,
                generation,
            )
        };
        assert!(read(&wire).is_ok());
        wire["active_operation"]["skip_reasons"]["root/b"] = rejected.clone();
        assert!(read(&wire).is_err());
    }
}

#[test]
fn candidate_active_operation_requires_an_integer_version_even_without_directory_copy() {
    let directory = Directory::new();
    let state_directory = ResolvedPath::new(&directory.0).unwrap();
    let mut locked = TaskLockedDocument::open_directory_copy(state_directory.clone()).unwrap();
    let operation = running_operation(&directory.0, "active", &["root/a"], Some(8));
    locked
        .transition(|document| document.set_operation(operation))
        .unwrap();
    let bytes = locked.document().snapshot_bytes().unwrap();
    assert!(matches!(
        TaskStateDocument::decode_schema_seven(&bytes, &directory.0),
        Err(TaskDocumentError::UnsupportedSchema { actual: 8 })
    ));
    let wire = serde_json::from_slice::<Value>(&bytes).unwrap();
    assert!(decode(&wire, &directory.0).is_ok());
    let mut missing = wire.clone();
    missing["active_operation"]
        .as_object_mut()
        .unwrap()
        .remove("schema_version");
    assert!(decode(&missing, &directory.0).is_err());
    for wrong in [json!(7), json!(null), json!(8.0), json!("8"), json!(9)] {
        let mut corrupted = wire.clone();
        corrupted["active_operation"]["schema_version"] = wrong;
        assert!(decode(&corrupted, &directory.0).is_err());
    }
    let positional = |value: &Value, fields: &[&str]| {
        Value::Array(fields.iter().map(|name| value[name].clone()).collect())
    };
    let mut corrupted = wire.clone();
    corrupted["active_operation"] = positional(
        &wire["active_operation"],
        &[
            "schema_version",
            "id",
            "desired_hash",
            "actions",
            "schedule",
            "skip_reasons",
            "graph",
        ],
    );
    assert!(decode(&corrupted, &directory.0).is_err());
    let mut corrupted = wire.clone();
    corrupted["active_operation"]["graph"] = positional(
        &wire["active_operation"]["graph"],
        &[
            "actions",
            "direct_edges",
            "barriers",
            "schedule",
            "stale_topology_snapshot",
        ],
    );
    assert!(decode(&corrupted, &directory.0).is_err());
    let mut corrupted = wire.clone();
    let action = &mut corrupted["active_operation"]["actions"]["root/a"];
    action["execution"] = positional(
        &action["execution"],
        &[
            "run",
            "working_directory",
            "inherit_env",
            "stdin",
            "timeout_seconds",
        ],
    );
    assert!(decode(&corrupted, &directory.0).is_err());
    let document = locked.document();
    let artifacts = (
        document
            .artifact_state_for_resolution(&state_directory, "root/a", true)
            .unwrap(),
        document
            .artifact_state_for_resolution(&state_directory, "root/a", false)
            .unwrap(),
    );
    locked
        .resolve(
            "active",
            "root/a",
            ResolutionChoice::ForgetKnown,
            ResolutionObservation::Unobserved,
            &bytes,
            artifacts,
        )
        .unwrap();
    let reopened = TaskStateDocument::decode_directory_copy(
        &std::fs::read(directory.0.join("state.json")).unwrap(),
        &directory.0,
    )
    .unwrap();
    assert!(reopened.operation().is_none());
    assert_eq!(
        reopened.manual_resolutions[0]
            .resolution_context
            .operation_schema_version,
        Some(DIRECTORY_COPY_STATE_SCHEMA)
    );
}

#[test]
fn closed_history_rejects_nonadjacent_mixed_generations_in_either_order() {
    let directory = Directory::new();
    let mut document = TaskStateDocument::empty_generation(8);
    let mut legacy = TaskStateDocument::empty_generation(7);
    legacy
        .set_operation(running_operation(&directory.0, "older", &["root/c"], None))
        .unwrap();
    forget(&mut legacy, "older", "root/c");
    let legacy_audit = legacy.manual_resolutions.pop().unwrap();
    let legacy_wire = serde_json::to_value(&legacy_audit).unwrap();

    document
        .set_operation(running_operation(
            &directory.0,
            "newer",
            &["root/a", "root/b"],
            Some(8),
        ))
        .unwrap();
    forget(&mut document, "newer", "root/a");
    let mut active_mismatch = serde_json::to_value(&document).unwrap();
    strip_versions(&mut active_mismatch["manual_resolutions"][0]["resolution_context"]);
    assert_eq!(
        decode(&active_mismatch, &directory.0)
            .unwrap_err()
            .to_string(),
        "audit operation schema version changed"
    );

    document.manual_resolutions.push(legacy_audit);
    forget(&mut document, "newer", "root/b");
    assert!(document.operation().is_none());
    let wire = serde_json::to_value(document).unwrap();
    assert_eq!(wire["manual_resolutions"][1], legacy_wire);
    let reopened = serde_json::to_value(decode(&wire, &directory.0).unwrap()).unwrap();
    assert_eq!(reopened, wire);

    for index in [0, 2] {
        let mut corrupted = wire.clone();
        strip_versions(&mut corrupted["manual_resolutions"][index]["resolution_context"]);
        assert_eq!(
            decode(&corrupted, &directory.0).unwrap_err().to_string(),
            "audit operation schema version changed"
        );
    }
}

#[test]
fn isolated_unversioned_closed_history_uses_the_legacy_shape() {
    let directory = Directory::new();
    let mut document = TaskStateDocument::empty_generation(8);
    document
        .set_operation(running_operation(
            &directory.0,
            "closed",
            &["root/a"],
            Some(8),
        ))
        .unwrap();
    forget(&mut document, "closed", "root/a");
    let wire = serde_json::to_value(document).unwrap();
    let context = &wire["manual_resolutions"][0]["resolution_context"];
    assert_eq!(context["operation_schema_version"], 8);
    assert_eq!(context["operation_before"]["schema_version"], 8);
    assert_eq!(context["operation_after"]["schema_version"], 8);

    let mut individually_legacy = wire.clone();
    strip_versions(&mut individually_legacy["manual_resolutions"][0]["resolution_context"]);
    assert!(decode(&individually_legacy, &directory.0).is_ok());

    for field in ["operation_before", "operation_after"] {
        let mut mixed = wire.clone();
        mixed["manual_resolutions"][0]["resolution_context"][field]
            .as_object_mut()
            .unwrap()
            .remove("schema_version");
        assert!(decode(&mixed, &directory.0).is_err());
    }
    for wrong in [json!(7), json!(null), json!(8.0), json!("8"), json!(9)] {
        let mut corrupted = wire.clone();
        let context = &mut corrupted["manual_resolutions"][0]["resolution_context"];
        context["operation_schema_version"] = wrong;
        assert!(decode(&corrupted, &directory.0).is_err());
    }
    std::fs::remove_dir_all(directory.0.join("resources")).unwrap();
    assert!(decode(&wire, &directory.0).is_ok());
    assert!(decode(&individually_legacy, &directory.0).is_ok());
}

#[test]
fn closed_mixed_audit_replays_tree_skips_and_preserves_staged_facts() {
    use DirectoryCopyTransition::{ArmGuard, RecoveredFailed, Running, Staged};

    let directory = Directory::new();
    let mut document = TaskStateDocument::empty_generation(8);
    let mut operation = running_operation(&directory.0, "mixed", &["root/a"], Some(8));
    let mut graph = operation.graph().unwrap();
    let path = |name: &str| ResolvedPath::new(directory.0.join(name)).unwrap();
    for (id, name) in [("root/pending", "pending"), ("root/staged", "staged")] {
        let resource_id = FullyQualifiedResourceId::parse(id).unwrap();
        let definition = DirectoryCopyDefinition::new(path("missing-source"), path(name)).unwrap();
        let applied_tree = TreeManifest::from_observed_entries(vec![TreeEntry {
            path: Vec::new(),
            kind: TreeEntryKind::Directory,
        }])
        .unwrap();
        let temporary = DirectoryCopyTemporary {
            path: path(&format!("{name}-temporary")),
            fingerprint: applied_tree.fingerprint().clone(),
        };
        let tree = PersistedDirectoryCopyAction::new(
            &DirectoryCopyAction::Create {
                old: None,
                final_effect: KnownDirectoryCopy {
                    resource_id: resource_id.clone(),
                    definition_hash: directory_copy_definition_hash(&definition).unwrap(),
                    definition,
                    applied_tree,
                },
            },
            Some(&temporary),
        )
        .unwrap();
        graph.actions.push(GraphAction {
            id: id.into(),
            resource_id,
            role: ActionRole::CurrentCreate,
            topology_authority: TopologyAuthority::default(),
            topology_delta: TopologyDelta::default(),
        });
        graph.schedule.push(id.into());
        operation
            .actions
            .insert(id.into(), RecordedMember::DirectoryCopy(Box::new(tree)));
    }
    graph.direct_edges.push(GraphDirectEdge {
        from: "root/a".into(),
        to: "root/pending".into(),
        origin: "depends_on",
    });
    operation.schedule = graph.schedule.clone();
    operation.graph = PersistedOperationGraph::from_graph(&graph);
    document.set_operation(operation).unwrap();
    for transition in [Running, Staged, ArmGuard] {
        document
            .transition_directory_copy("root/staged", transition)
            .unwrap();
    }
    forget(&mut document, "mixed", "root/a");
    document
        .transition_directory_copy("root/staged", RecoveredFailed)
        .unwrap();
    document.close_operation().unwrap();

    let wire = serde_json::to_value(document).unwrap();
    let context = &wire["manual_resolutions"][0]["resolution_context"];
    assert_eq!(
        context["operation_before"]["actions"]["root/staged"],
        context["operation_after"]["actions"]["root/staged"]
    );
    assert_eq!(
        context["operation_after"]["actions"]["root/pending"]["status"],
        "skipped"
    );
    assert_eq!(
        context["operation_after"]["skip_reasons"]["root/pending"],
        json!({"kind": "dependency", "blocking_action_id": "root/a"})
    );
    let reopened = decode(&wire, &directory.0).unwrap();
    assert!(reopened.operation().is_none());

    let mut legacy = wire.clone();
    strip_versions(&mut legacy["manual_resolutions"][0]["resolution_context"]);
    assert_eq!(
        decode(&legacy, &directory.0).unwrap_err().to_string(),
        "Directory Copy action requires a versioned operation"
    );
    for (field, changed) in [
        ("temporary_cleanup_guard", json!("clear")),
        ("publication_attempted", json!(true)),
    ] {
        let mut corrupted = wire.clone();
        let action = &mut corrupted["manual_resolutions"][0]["resolution_context"]["operation_after"]
            ["actions"]["root/staged"];
        action[field] = changed;
        let action: PersistedDirectoryCopyAction = serde_json::from_value(action.clone()).unwrap();
        assert!(action.decode().is_ok());
        assert!(decode(&corrupted, &directory.0).is_err());
    }
    let mut changed_temporary = wire.clone();
    let action = &mut changed_temporary["manual_resolutions"][0]["resolution_context"]["operation_after"]
        ["actions"]["root/staged"];
    let changed_path = json!(path("changed-temporary").as_path());
    action["temporary"]["path"] = changed_path.clone();
    action["temporary"]["predicate"]["target_path"] = changed_path.clone();
    action["postcondition"]["temporary"]["target_path"] = changed_path;
    let action: PersistedDirectoryCopyAction = serde_json::from_value(action.clone()).unwrap();
    assert!(action.decode().is_ok());
    assert!(decode(&changed_temporary, &directory.0).is_err());

    let mut changed_skip = wire;
    changed_skip["manual_resolutions"][0]["resolution_context"]["operation_after"]["skip_reasons"]
        ["root/pending"] = json!({"kind": "global_abort", "initiating_action_id": "root/a"});
    assert!(decode(&changed_skip, &directory.0).is_err());
}

#[test]
fn adopted_task_provenance_is_limited_to_supported_known_premises() {
    let directory = Directory::new();
    let mut document = TaskStateDocument::empty();
    let mut operation = running_operation(
        &directory.0,
        "changing",
        &["root/a"],
        Some(CURRENT_MANAGED_GENERATION),
    );
    let action = operation.task_action_mut("root/a").unwrap();
    let adopted = adopted_known(action);
    document
        .set_task_known("root/a", Some(adopted.clone()))
        .unwrap();

    let read =
        |wire: &Value| TaskStateDocument::decode(&serde_json::to_vec(wire).unwrap(), &directory.0);
    let known = serde_json::to_value(&document).unwrap();
    assert!(read(&known).is_ok());
    for (field, replacement) in [
        ("managed_data", json!({"unexpected": "value"})),
        ("resolution_id", json!("manual-only")),
        ("artifact", json!({"hash": "invalid", "path": "invalid"})),
    ] {
        let mut corrupted = known.clone();
        corrupted["resources"]["root/a"]["effect"][field] = replacement;
        assert!(read(&corrupted).is_err(), "accepted {field}");
    }
    for generation in [7, 8] {
        let mut historical = known.clone();
        historical["schema_version"] = json!(generation);
        assert!(
            TaskStateDocument::decode_generation(
                &serde_json::to_vec(&historical).unwrap(),
                &directory.0,
                generation
            )
            .is_err()
        );
    }

    action.old_definition_hash = Some(adopted.definition_hash);
    action.old_effect = Some(adopted.effect);
    let mut graph = operation.graph().unwrap();
    graph.actions[0].role = ActionRole::CurrentChange;
    operation.graph = PersistedOperationGraph::from_graph(&graph);
    document.set_operation(operation).unwrap();
    let active = serde_json::to_value(&document).unwrap();
    assert!(read(&active).is_ok());

    let mut corrupted = active.clone();
    corrupted["active_operation"]["schema_version"] = json!(8);
    assert!(read(&corrupted).is_err());

    let mut corrupted = active.clone();
    corrupted["active_operation"]["actions"]["root/a"]["final_effect"]["origin"] =
        json!("adoption");
    assert!(read(&corrupted).is_err());

    document
        .resolve_action_with_id(
            "changing",
            "root/a",
            ResolutionChoice::Applied,
            ResolutionObservation::Satisfied,
            "applied-after-adoption".into(),
        )
        .unwrap();
    let closed = serde_json::to_value(&document).unwrap();
    assert_eq!(
        serde_json::to_value(read(&closed).unwrap()).unwrap(),
        closed
    );
    assert_eq!(
        closed["manual_resolutions"][0]["known_delta"]["before"]["effect"]["origin"],
        "adoption"
    );
    assert_eq!(
        closed["manual_resolutions"][0]["known_delta"]["after"]["effect"]["origin"],
        "manual_resolution"
    );
    assert_eq!(
        closed["manual_resolutions"][0]["resolution_context"]["operation_schema_version"],
        CURRENT_MANAGED_GENERATION
    );
    for generation in [7, 8] {
        let mut corrupted = closed.clone();
        let context = &mut corrupted["manual_resolutions"][0]["resolution_context"];
        if generation == 7 {
            strip_versions(context);
        } else {
            context["operation_schema_version"] = json!(8);
            for snapshot in ["operation_before", "operation_after"] {
                context[snapshot]["schema_version"] = json!(8);
            }
        }
        assert!(read(&corrupted).is_err());
    }
    let mut corrupted = closed.clone();
    corrupted["manual_resolutions"][0]["known_delta"]["after"]["effect"]["origin"] =
        json!("adoption");
    assert!(read(&corrupted).is_err());
}
