use super::*;
use crate::{
    application::queries::{
        DiffReport, TaskInspectionReport,
        directory_copy::{
            CandidateInspectionReport, DirectoryCopyInspectionRow, DirectoryCopyObservation,
            DirectoryCopyUnavailable, TreeChange, TreeChangeKind,
        },
    },
    cli::args::InspectionOutput,
    domain::{
        diagnostic::DirectoryCopyBlockReason,
        directory_copy::{
            DirectoryCopyAction, DirectoryCopyTarget, DirectoryCopyTemporary, TreeEntry,
            TreeEntryKind, TreeManifest,
        },
        hashes::directory_copy_definition_hash,
        ids::{FullyQualifiedResourceId, ProfileId},
        paths::ResolvedPath,
        plan::{ActionRole, GraphAction, PlannedActionGraph, PlannedDirectoryCopyAction},
    },
    state::{directory_copy::PersistedDirectoryCopyAction, task_document::TaskOperationDocument},
};
use serde_json::{Value, json};

fn path(name: &str) -> ResolvedPath {
    ResolvedPath::new(std::env::temp_dir().join("loadout-render").join(name)).unwrap()
}

fn profile() -> ProfileId {
    ProfileId::parse("base").unwrap()
}

fn desired_tree() -> ResolvedDirectoryCopy {
    ResolvedDirectoryCopy {
        resource_id: FullyQualifiedResourceId::parse("base/tree").unwrap(),
        definition: DirectoryCopyDefinition::new(path("source"), path("target")).unwrap(),
        source_tree: TreeManifest::from_observed_entries(vec![TreeEntry {
            path: vec![],
            kind: TreeEntryKind::Directory,
        }])
        .unwrap(),
    }
}

fn known_tree() -> KnownDirectoryCopy {
    let desired = desired_tree();
    KnownDirectoryCopy {
        resource_id: desired.resource_id,
        definition_hash: directory_copy_definition_hash(&desired.definition).unwrap(),
        definition: desired.definition,
        applied_tree: desired.source_tree,
    }
}

fn json_output() -> InspectionOutput {
    InspectionOutput {
        format: OutputFormat::Json,
        verbose: false,
    }
}

fn empty_inspection() -> TaskInspectionReport {
    TaskInspectionReport {
        root_profile: Some(profile()),
        desired_error: None,
        file_resources: vec![],
        task_resources: vec![],
        active_operation: None,
        has_unavailable_observation: false,
        inspection_initialization_error: None,
    }
}

fn empty_plan() -> PlanReport {
    PlanReport {
        profile: profile(),
        plan: Plan::new([], []).unwrap(),
        phases: vec![],
        resources: vec![],
    }
}

fn document(render: impl FnOnce(&mut Vec<u8>)) -> Value {
    let mut bytes = Vec::new();
    render(&mut bytes);
    serde_json::from_slice(&bytes).unwrap()
}

const FORMAT_VERSION: u32 = 4;

fn assert_same_report(current: Value, candidate: Value) {
    assert_eq!(current["format_version"], FORMAT_VERSION);
    assert_eq!(current, candidate);
}

#[test]
fn version_four_preserves_report_fields_without_directory_copies() {
    let profiles = ProfileListReport { profiles: vec![] };
    let config = ConfigurationReport {
        configuration_path: path("config.yaml"),
        default_profile: None,
        stores: vec![],
    };
    let desired = CandidateDesiredResourcesReport {
        existing: DesiredResourcesReport {
            root_profile: profile(),
            resources: vec![],
            orchestration: vec![],
        },
        directory_copies: vec![],
    };
    let known = CandidateKnownResourcesReport {
        existing: KnownResourcesReport {
            resources: vec![],
            tasks: vec![],
        },
        directory_copies: vec![],
    };
    let plan = empty_plan();
    let report = CandidateInspectionReport {
        existing: empty_inspection(),
        directory_copies: vec![],
    };

    assert_same_report(
        document(|out| profile_list(out, &profiles, OutputFormat::Json).unwrap()),
        document(|out| {
            profile_list_with_version(out, &profiles, OutputFormat::Json, JsonVersion::CURRENT)
                .unwrap()
        }),
    );
    assert_same_report(
        document(|out| {
            config_list(out, &config, OutputFormat::Json).unwrap();
        }),
        document(|out| {
            config_list_with_version(out, &config, OutputFormat::Json, JsonVersion::CURRENT)
                .unwrap();
        }),
    );
    assert_same_report(
        document(|out| desired_resources(out, &desired.existing, OutputFormat::Json).unwrap()),
        document(|out| candidate_desired_resources(out, &desired, OutputFormat::Json).unwrap()),
    );
    assert_same_report(
        document(|out| known_resources(out, &known.existing, OutputFormat::Json).unwrap()),
        document(|out| candidate_known_resources(out, &known, OutputFormat::Json).unwrap()),
    );
    assert_same_report(
        document(|out| {
            plan_json(out, &plan, &[]).unwrap();
        }),
        document(|out| {
            plan_json_with_version(out, &plan, &[], JsonVersion::CURRENT).unwrap();
        }),
    );
    for diff in [false, true] {
        assert_same_report(
            document(|out| {
                task_inspection(out, &report.existing, diff, json_output(), &[]).unwrap();
            }),
            document(|out| {
                candidate_inspection(out, &report, diff, json_output(), &[]).unwrap();
            }),
        );
    }
    assert_eq!(
        document(|out| {
            diff(
                out,
                &DiffReport {
                    resources: vec![],
                    inspection_initialization_error: None,
                    active_operation: None,
                },
                json_output(),
            )
            .unwrap();
        })["format_version"],
        FORMAT_VERSION
    );
}

#[test]
fn candidate_lists_report_directory_copy_facts_without_manifests() {
    let tree = desired_tree();
    let known = known_tree();
    let expected = json!({
        "resource_id": "base/tree",
        "kind": "directory_copy",
        "source_path": { "display": tree.definition.source_path.to_string() },
        "target_path": { "display": tree.definition.target_path.to_string() },
        "content_fingerprint": tree.source_tree.fingerprint().as_str(),
    });
    let mut desired_fields = expected.clone();
    desired_fields["phase"] = Value::Null;
    desired_fields["depends_on"] = json!([]);
    let desired_report = CandidateDesiredResourcesReport {
        existing: DesiredResourcesReport {
            root_profile: profile(),
            resources: vec![],
            orchestration: vec![ResolvedResourceOrchestration::new(
                tree.resource_id.clone(),
                None,
                vec![],
            )],
        },
        directory_copies: vec![tree],
    };
    assert_eq!(
        document(
            |out| candidate_desired_resources(out, &desired_report, OutputFormat::Json).unwrap()
        )["resources"],
        json!([desired_fields])
    );
    let known_report = CandidateKnownResourcesReport {
        existing: KnownResourcesReport {
            resources: vec![],
            tasks: vec![],
        },
        directory_copies: vec![known],
    };
    assert_eq!(
        document(|out| candidate_known_resources(out, &known_report, OutputFormat::Json).unwrap())
            ["resources"],
        json!([expected])
    );
}

#[test]
fn candidate_inspection_keeps_tree_changes_beside_observations() {
    let tree = known_tree();
    let changes = [
        ("added-empty", TreeChangeKind::Added),
        ("changed-kind", TreeChangeKind::Changed),
        ("removed-empty", TreeChangeKind::Removed),
    ];
    let mut report = CandidateInspectionReport {
        existing: empty_inspection(),
        directory_copies: vec![DirectoryCopyInspectionRow {
            resource_id: tree.resource_id.clone(),
            desired: Some(desired_tree()),
            known: Some(tree.clone()),
            target_path: tree.definition.target_path,
            actual: Some(DirectoryCopyObservation::Expected(
                tree.applied_tree.fingerprint().clone(),
            )),
            source_changes: Some(
                changes
                    .into_iter()
                    .map(|(path, change)| TreeChange {
                        path: vec![path.into()],
                        change,
                    })
                    .collect(),
            ),
            target_changes: Some(vec![]),
        }],
    };
    let status = document(|out| {
        assert_eq!(
            candidate_inspection(out, &report, false, json_output(), &[]).unwrap(),
            0
        )
    });
    let row = &status["resources"][0];
    assert_eq!(row["relationship"], "definitions_match");
    assert_eq!(row["observations"][0]["comparison"], "known_to_actual");
    assert_eq!(
        row["observations"][0]["result"]["status"],
        "expected_directory_copy"
    );
    assert_eq!(row["target_changes"], json!([]));
    assert_eq!(
        row["source_changes"],
        json!([
            {"path": ["added-empty"], "change": "added"},
            {"path": ["changed-kind"], "change": "changed"},
            {"path": ["removed-empty"], "change": "removed"},
        ])
    );
    assert!(row["observations"][0].get("source_changes").is_none());
    let mut text = Vec::new();
    candidate_inspection(&mut text, &report, false, InspectionOutput::default(), &[]).unwrap();
    let text = String::from_utf8(text).unwrap();
    assert!(text.contains(
        "Source changes\n    added added-empty\n    changed changed-kind\n    removed removed-empty"
    ));
    assert!(!text.contains("Target changes"));

    let failed_path = report.directory_copies[0]
        .target_path
        .as_path()
        .join("blocked");
    let row = &mut report.directory_copies[0];
    row.desired = None;
    row.source_changes = None;
    row.target_changes = None;
    row.actual = Some(DirectoryCopyObservation::Unavailable {
        path: Some(failed_path.clone()),
        message: "blocked traversal".into(),
        reason: DirectoryCopyUnavailable::ObservationFailed,
    });
    let diff = document(|out| {
        assert_eq!(
            candidate_inspection(out, &report, true, json_output(), &[]).unwrap(),
            1
        )
    });
    let row = &diff["resources"][0];
    assert_eq!(row["kind"], "directory_copy");
    assert_eq!(
        row["observations"][0]["result"],
        json!({
            "status": "unavailable",
            "reason": "observation_failed",
            "message": "blocked traversal",
            "failing_path": {"display": failed_path.to_string_lossy()},
        })
    );
    assert!(row.get("source_changes").is_none());
    assert!(row.get("target_changes").is_none());

    report.directory_copies[0].actual = Some(DirectoryCopyObservation::Unavailable {
        path: None,
        message: "cannot open home".into(),
        reason: DirectoryCopyUnavailable::InspectorInitialization,
    });
    let diff = document(|out| {
        assert_eq!(
            candidate_inspection(out, &report, true, json_output(), &[]).unwrap(),
            1
        );
    });
    assert_eq!(
        diff["resources"][0]["observations"][0]["result"],
        json!({
            "status": "unavailable",
            "reason": "inspector_initialization",
            "message": "cannot open home",
        })
    );

    report.directory_copies[0].actual = Some(DirectoryCopyObservation::UnsafeParent {
        path: failed_path.clone(),
        safety: crate::domain::actual::ParentSafety::Symlink,
    });
    let diff = document(|out| {
        assert_eq!(
            candidate_inspection(out, &report, true, json_output(), &[]).unwrap(),
            0
        );
    });
    assert_eq!(
        diff["resources"][0]["observations"][0]["result"],
        json!({
            "status": "unsafe_path",
            "parent_safety": "symlink",
        })
    );
    let mut text = Vec::new();
    candidate_inspection(&mut text, &report, true, InspectionOutput::default(), &[]).unwrap();
    assert!(
        String::from_utf8(text)
            .unwrap()
            .contains(failed_path.to_string_lossy().as_ref())
    );
}

#[test]
fn candidate_plan_and_active_operation_share_directory_copy_action_names() {
    let tree = known_tree();
    let id = tree.resource_id.as_str().to_owned();
    let action = DirectoryCopyAction::Create {
        old: None,
        final_effect: tree.clone(),
    };
    let plan = PlanReport {
        plan: Plan::new_with_resource_actions(
            [PlannedResourceAction::DirectoryCopy(Box::new(
                PlannedDirectoryCopyAction::Mutation(action.clone()),
            ))],
            [],
        )
        .unwrap(),
        ..empty_plan()
    };
    let plan = document(|out| {
        assert_eq!(
            plan_json_with_version(out, &plan, &[], JsonVersion::CURRENT).unwrap(),
            0
        )
    });
    assert_eq!(plan["actions"][0]["kind"], "create_directory_copy");
    assert_eq!(plan["actions"][0]["reason"], "target_missing");
    let operation = TaskOperationDocument::new_directory_copy(
        "operation".into(),
        format!("sha256:{}", "0".repeat(64)),
        BTreeMap::from([(
            id.clone(),
            PersistedDirectoryCopyAction::new(
                &action,
                Some(&DirectoryCopyTemporary {
                    path: path("temporary"),
                    fingerprint: tree.applied_tree.fingerprint().clone(),
                }),
            )
            .unwrap(),
        )]),
        BTreeMap::new(),
        BTreeMap::new(),
        &PlannedActionGraph {
            actions: vec![GraphAction {
                id: id.clone(),
                resource_id: tree.resource_id.clone(),
                role: ActionRole::CurrentCreate,
                topology_authority: Default::default(),
                topology_delta: Default::default(),
            }],
            schedule: vec![id],
            ..Default::default()
        },
    )
    .unwrap();
    let report = CandidateInspectionReport {
        existing: TaskInspectionReport {
            active_operation: Some(operation),
            ..empty_inspection()
        },
        directory_copies: vec![],
    };
    let status = document(|out| {
        candidate_inspection(out, &report, false, json_output(), &[]).unwrap();
    });
    assert_eq!(
        status["active_operation"],
        json!({
            "operation_id": "operation",
            "actions": [{
                "action_id": "base/tree",
                "resource_id": "base/tree",
                "kind": "create_directory_copy",
                "status": "pending",
                "target_path": {"display": tree.definition.target_path.to_string()},
            }],
        })
    );
}

#[test]
fn update_status_and_diff_report_recorded_action_order_and_status() {
    let record = |id: &str, status: &str| {
        serde_json::from_value(json!({
            "kind": "update_task",
            "resource_id": id,
            "environment_config": "fixture-config",
            "definition_hash": "fixture-definition",
            "artifact": {"hash": "fixture-artifact", "path": "fixture"},
            "precondition": {"kind": "task_observation", "source": "old", "result": "satisfied"},
            "postcondition": {"kind": "task_observation", "source": "old", "result": "satisfied"},
            "launch_attempted": status == "uncertain",
            "verified_outcome": null,
            "status": status,
        }))
        .unwrap()
    };
    let operation = TaskOperationDocument::new(
        "refresh".into(),
        "fixture-desired".into(),
        BTreeMap::from([
            ("base/a".into(), record("base/a", "pending")),
            ("base/z".into(), record("base/z", "uncertain")),
        ]),
        PlannedActionGraph {
            schedule: vec!["base/z".into(), "base/a".into()],
            ..Default::default()
        },
    );
    let report = CandidateInspectionReport {
        existing: TaskInspectionReport {
            active_operation: Some(operation),
            ..empty_inspection()
        },
        directory_copies: vec![],
    };
    for diff in [false, true] {
        let json = document(|out| {
            candidate_inspection(out, &report, diff, json_output(), &[]).unwrap();
        });
        assert_eq!(json["format_version"], FORMAT_VERSION);
        assert_eq!(
            json["active_operation"],
            json!({
                "operation_id": "refresh",
                "actions": [
                    {"action_id": "base/z", "resource_id": "base/z", "kind": "update_task", "status": "uncertain"},
                    {"action_id": "base/a", "resource_id": "base/a", "kind": "update_task", "status": "pending"}
                ]
            })
        );
        let mut output = Vec::new();
        candidate_inspection(&mut output, &report, diff, InspectionOutput::default(), &[]).unwrap();
        let output = String::from_utf8(output).unwrap();
        assert!(
            output.contains(
                "  base/z: update_task base/z: uncertain\n  base/a: update_task base/a: pending\n"
            ),
            "{output}"
        );
    }
}

#[test]
fn candidate_plan_reports_the_path_of_an_unsafe_tree_entry() {
    let tree = desired_tree();
    let failed_path = tree.definition.target_path.as_path().join("unsafe");
    let report = PlanReport {
        plan: Plan::new(
            [],
            [
                Diagnostic::DirectoryCopyBlocked {
                    resource_id: tree.resource_id.clone(),
                    target_path: tree.definition.target_path.clone(),
                    reason: DirectoryCopyBlockReason::UnexpectedTarget(
                        DirectoryCopyTarget::Unsafe {
                            path: failed_path.clone(),
                        },
                    ),
                },
                Diagnostic::DirectoryCopyBlocked {
                    resource_id: tree.resource_id.clone(),
                    target_path: tree.definition.target_path.clone(),
                    reason: DirectoryCopyBlockReason::DisjointnessUnavailable(failed_path.clone()),
                },
                Diagnostic::DirectoryCopyBlocked {
                    resource_id: tree.resource_id,
                    target_path: tree.definition.target_path,
                    reason: DirectoryCopyBlockReason::Relocation,
                },
            ],
        )
        .unwrap(),
        ..empty_plan()
    };
    let plan = document(|out| {
        assert_eq!(
            plan_json_with_version(out, &report, &[], JsonVersion::CURRENT).unwrap(),
            2
        )
    });
    assert_eq!(plan["diagnostics"][0]["kind"], "unexpected_target");
    assert_eq!(
        plan["diagnostics"][0]["observation"],
        json!({
            "status": "unsafe_tree",
            "failing_path": {"display": failed_path.to_string_lossy()},
        })
    );
    assert_eq!(
        plan["diagnostics"][1]["observation"]["status"],
        "unavailable"
    );
    assert_eq!(
        plan["diagnostics"][1]["observation"]["failing_path"],
        json!({"display": failed_path.to_string_lossy()})
    );
    assert_eq!(
        plan["diagnostics"][2]["kind"],
        "unsupported_resource_effect"
    );
    assert_eq!(plan["diagnostics"][2]["effect"], "directory_copy");
    let mut errors = Vec::new();
    assert_eq!(
        super::plan(&mut Vec::new(), &mut errors, &report, false).unwrap(),
        2
    );
    let errors = String::from_utf8(errors).unwrap();
    assert!(errors.contains(failed_path.to_string_lossy().as_ref()));
    assert!(errors.contains("relocation is unsupported"));
}

#[test]
fn candidate_status_merges_effect_changes_and_uses_the_known_observation() {
    use crate::{
        application::queries::{StatusActual, StatusResource},
        domain::{actual::ActualFileLink, file_link::ResolvedFileLink, known::KnownFileLink},
    };
    let tree = desired_tree();
    let target = path("legacy-target");
    let link = ResolvedFileLink::new(
        tree.resource_id.clone(),
        path("legacy-source"),
        target.clone(),
    )
    .unwrap();
    let known = KnownFileLink::from_resolved(&link);
    let observation = TargetObservation::ExpectedLink {
        link_target: known.link_target().clone(),
    };
    let known_file = StatusResource {
        resource_id: tree.resource_id.clone(),
        desired: None,
        known: Some(known.into()),
        actual: StatusActual::Available(ActualFileLink::new(target, observation).unwrap().into()),
    };
    let mut report = CandidateInspectionReport {
        existing: TaskInspectionReport {
            file_resources: vec![known_file],
            ..empty_inspection()
        },
        directory_copies: vec![DirectoryCopyInspectionRow {
            resource_id: tree.resource_id.clone(),
            desired: Some(tree.clone()),
            known: None,
            target_path: tree.definition.target_path.clone(),
            actual: None,
            source_changes: None,
            target_changes: None,
        }],
    };
    let first = document(|out| {
        assert_eq!(
            candidate_inspection(out, &report, false, json_output(), &[]).unwrap(),
            0
        )
    });
    assert_eq!(first["resources"].as_array().unwrap().len(), 1);
    let row = &first["resources"][0];
    assert_eq!(row["relationship"], "definition_changed");
    assert_eq!(row["desired"]["kind"], "directory_copy");
    assert_eq!(row["known"]["kind"], "file_link");
    assert_eq!(row["observations"].as_array().unwrap().len(), 1);
    assert_eq!(row["observations"][0]["kind"], "file_link");
    assert_eq!(row["observations"][0]["comparison"], "known_to_actual");

    let known = known_tree();
    report.existing.file_resources[0] = StatusResource {
        resource_id: tree.resource_id,
        desired: Some(link.into()),
        known: None,
        actual: StatusActual::NotObserved,
    };
    let row = &mut report.directory_copies[0];
    row.desired = None;
    row.actual = Some(DirectoryCopyObservation::Expected(
        known.applied_tree.fingerprint().clone(),
    ));
    row.known = Some(known);
    let second = document(|out| {
        assert_eq!(
            candidate_inspection(out, &report, false, json_output(), &[]).unwrap(),
            0
        )
    });
    assert_eq!(second["resources"].as_array().unwrap().len(), 1);
    let row = &second["resources"][0];
    assert_eq!(row["relationship"], "definition_changed");
    assert_eq!(row["desired"]["kind"], "file_link");
    assert_eq!(row["known"]["kind"], "directory_copy");
    assert_eq!(row["observations"].as_array().unwrap().len(), 1);
    assert_eq!(row["observations"][0]["kind"], "directory_copy");
    assert_eq!(row["observations"][0]["comparison"], "known_to_actual");
}

#[cfg(any(target_os = "linux", windows))]
#[test]
fn candidate_queries_render_real_directory_copy_reports() {
    use crate::{
        application::{
            apply::apply_directory_copy_candidate,
            queries::{DeclarationRequest, directory_copy},
        },
        inspection::task_approval::ApprovalSet,
        resolver::ResolverContext,
    };
    use std::{
        fs,
        path::PathBuf,
        time::{SystemTime, UNIX_EPOCH},
    };

    struct Fixture(PathBuf);
    impl Drop for Fixture {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let base = std::env::temp_dir().join(format!(
        "loadout-unit7-render-{}-{unique}",
        std::process::id()
    ));
    fs::create_dir(&base).unwrap();
    let fixture = Fixture(base);
    let root =
        ResolvedPath::from_platform_canonicalized(fs::canonicalize(&fixture.0).unwrap()).unwrap();
    let root = root.as_path();
    for directory in ["home", "profiles", "runtime", "store/tree"] {
        fs::create_dir_all(root.join(directory)).unwrap();
    }
    fs::write(root.join("runtime/config.yaml"), "").unwrap();
    fs::write(
        root.join("environment.yaml"),
        "schema_version: 2
default_profile: base
profile_discovery: { paths: [profiles] }
stores: { main: { type: local, properties: { path: store } } }
",
    )
    .unwrap();
    fs::write(root.join("profiles/base.yaml"), "schema_version: 10
id: base
resources:
  tree:
    type: file
    properties: { kind: directory, operation: copy, source: { store: main, path: tree }, target: ~/target }
").unwrap();
    fs::write(root.join("store/tree/bits"), "fixture before change").unwrap();
    let request = DeclarationRequest {
        context: ResolverContext::new(
            root.join("home"),
            root.join("runtime/config.yaml"),
            root.join("environment.yaml"),
            root.join("state"),
        )
        .unwrap(),
        root: None,
    };
    let context = &request.context;
    let approvals = ApprovalSet::new(&[]);
    let mut observe = |_: &str, _, _: crate::inspection::task::TaskObservation| {
        panic!("file reports must not launch Task observation")
    };

    let profiles = directory_copy::profiles(context).unwrap();
    assert_eq!(
        document(|out| profile_list_with_version(
            out,
            &profiles,
            OutputFormat::Json,
            JsonVersion::CURRENT
        )
        .unwrap()),
        json!({
            "format_version": 4, "view": "declarations", "profiles": [{"profile_id": "base"}],
        })
    );
    let config = crate::application::queries::configuration_report(context).unwrap();
    let config = document(|out| {
        config_list_with_version(out, &config, OutputFormat::Json, JsonVersion::CURRENT).unwrap();
    });
    assert_eq!(config["format_version"], 4);
    assert_eq!(config["stores"][0]["store_id"], "main");
    let desired = directory_copy::desired_resources(&request).unwrap();
    let desired =
        document(|out| candidate_desired_resources(out, &desired, OutputFormat::Json).unwrap());
    assert_eq!(desired["format_version"], 4);
    assert_eq!(desired["resources"][0]["kind"], "directory_copy");
    let planned = directory_copy::plan(&request, &approvals, &mut observe).unwrap();
    let planned = document(|out| {
        assert_eq!(
            plan_json_with_version(out, &planned, &[], JsonVersion::CURRENT).unwrap(),
            0
        )
    });
    assert_eq!(planned["format_version"], 4);
    assert_eq!(planned["actions"][0]["kind"], "create_directory_copy");
    assert!(!root.join("state").exists());
    assert!(!root.join("home/target").exists());

    apply_directory_copy_candidate(
        &request,
        |_, _| true,
        &mut |_| {},
        &mut |_| {},
        &mut |message| panic!("{message}"),
    )
    .unwrap();
    let known = directory_copy::known_resources(context.state_directory()).unwrap();
    let known = document(|out| candidate_known_resources(out, &known, OutputFormat::Json).unwrap());
    assert_eq!(known["format_version"], 4);
    assert_eq!(
        known["resources"][0]["content_fingerprint"],
        desired["resources"][0]["content_fingerprint"]
    );
    fs::write(root.join("store/tree/bits"), "new Source bytes").unwrap();
    fs::create_dir(root.join("store/tree/empty")).unwrap();
    fs::remove_file(root.join("home/target/bits")).unwrap();
    fs::create_dir(root.join("home/target/bits")).unwrap();
    let status = directory_copy::status(&request, &approvals, &mut observe).unwrap();
    let status = document(|out| {
        assert_eq!(
            candidate_inspection(out, &status, false, json_output(), &[]).unwrap(),
            0
        )
    });
    assert_eq!(status["format_version"], 4);
    assert_eq!(status["resources"][0]["relationship"], "definitions_match");
    assert_eq!(
        status["resources"][0]["source_changes"],
        json!([
            {"path": ["bits"], "change": "changed"},
            {"path": ["empty"], "change": "added"},
        ])
    );
    assert_eq!(
        status["resources"][0]["target_changes"],
        json!([{"path": ["bits"], "change": "changed"}])
    );
    assert_eq!(
        status["resources"][0]["observations"][0]["result"]["status"],
        "other_directory_tree"
    );

    fs::rename(root.join("environment.yaml"), root.join("moved-env.yaml")).unwrap();
    fs::rename(root.join("profiles"), root.join("moved-profiles")).unwrap();
    fs::rename(root.join("store"), root.join("moved-store")).unwrap();
    let diff = directory_copy::diff(
        context.home_directory(),
        context.state_directory(),
        &approvals,
        &mut observe,
    )
    .unwrap();
    let diff = document(|out| {
        assert_eq!(
            candidate_inspection(out, &diff, true, json_output(), &[]).unwrap(),
            0
        )
    });
    assert_eq!(diff["format_version"], 4);
    assert_eq!(
        diff["resources"][0]["target_changes"],
        status["resources"][0]["target_changes"]
    );
    assert!(diff["resources"][0].get("source_changes").is_none());
}

#[test]
fn known_reports_show_adoption_without_a_resolution_id() {
    use crate::state::task_record::TaskKnownMember;

    let member: TaskKnownMember = serde_json::from_value(json!({
        "definition_hash": "sha256:fixture",
        "effect": {
            "kind": "task",
            "environment_config": "config.yaml",
            "observe_hash": "sha256:observe",
            "artifact": {"hash": "sha256:artifact", "path": "resources/fixture"},
            "removal": {"kind": "persistent"},
            "managed_data": {},
            "origin": "adoption"
        }
    }))
    .unwrap();
    let report = KnownResourcesReport {
        resources: vec![],
        tasks: vec![("base/job".into(), member)],
    };
    assert_eq!(
        document(|out| known_resources(out, &report, OutputFormat::Json).unwrap()),
        json!({
            "format_version": 4,
            "view": "known",
            "resources": [{
                "resource_id": "base/job",
                "kind": "task",
                "definition_hash": "sha256:fixture",
                "origin": "adoption"
            }]
        })
    );
    let mut text = Vec::new();
    known_resources(&mut text, &report, OutputFormat::Text).unwrap();
    assert_eq!(
        String::from_utf8(text).unwrap(),
        "Known resources: 1\nbase/job: task, definition_hash: sha256:fixture, origin: adoption\n"
    );
}
