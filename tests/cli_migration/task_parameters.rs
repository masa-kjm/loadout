use super::*;

const APPLY: &[&str] = &["--yes", "--allow-observe"];
const PROFILES: &str = "portable/profiles";

fn write_profile(fixture: &Fixture, id: &str, declaration: &Value) {
    let path = fixture.root.join(PROFILES).join(format!("{id}.yaml"));
    fs::write(path, serde_yaml::to_string(declaration).unwrap()).unwrap();
}

fn write_root(fixture: &Fixture, includes: &[Value]) {
    write_profile(
        fixture,
        "base",
        &json!({"schema_version": CURRENT_MANAGED_GENERATION, "id": "base", "includes": includes, "resources": {}}),
    );
}

fn task_include(alias: &str, effect: &str, key: &str, note: &str) -> Value {
    json!({
        "id": "tool", "as": alias, "with": {
            "effect": effect, "key": key, "empty": "",
            "observe-note": note, "apply-note": note, "remove-note": note
        }
    })
}

fn task_resource(fixture: &Fixture, bindings: Option<&Value>) -> Value {
    let executable = task_process(fixture);
    let argument = |name: &str| match bindings {
        Some(bindings) => bindings[name].clone(),
        None => json!({"parameter": name}),
    };
    let execution = |role: &str| {
        json!({
            "working_directory": fixture.root.join("home"),
            "timeout_seconds": TASK_TIMEOUT_SECONDS,
            "run": {"process": {
                "executable": executable,
                "arguments": [
                    "record-task", role, argument("effect"), argument("empty"),
                    argument(&format!("{role}-note")), "end"
                ]
            }}
        })
    };
    json!({
        "type": "task", "properties": {
            "effect_key": argument("key"),
            "observe": execution("observe"),
            "apply": execution("apply"),
            "remove": execution("remove")
        }
    })
}

fn task_profile(fixture: &Fixture) -> Value {
    json!({
        "schema_version": CURRENT_MANAGED_GENERATION, "id": "tool",
        "parameters": {
            "effect": "string", "key": "string", "empty": "string",
            "observe-note": "string", "apply-note": "string", "remove-note": "string"
        },
        "resources": {"job": task_resource(fixture, None)}
    })
}

fn fixture_with_task_profile() -> Fixture {
    let fixture = Fixture::new();
    fixture.state(CURRENT_MANAGED_GENERATION);
    write_profile(&fixture, "tool", &task_profile(&fixture));
    fixture
}

fn read_state(fixture: &Fixture) -> Value {
    serde_json::from_slice(&fs::read(fixture.root.join(STATE)).unwrap()).unwrap()
}

fn assert_invocations(
    fixture: &Fixture,
    effect: &str,
    role: &str,
    note: &str,
    expected_count: Option<usize>,
) {
    let path = fixture
        .root
        .join("home")
        .join(format!("{effect}.{role}.argv"));
    if expected_count == Some(0) {
        assert!(!path.exists(), "unexpected invocation in {path:?}");
        return;
    }
    let log = fs::read_to_string(&path).unwrap();
    let expected = format!("{:?}", ["record-task", role, effect, "", note, "end"]);
    assert!(!log.is_empty(), "expected an invocation in {path:?}");
    for invocation in log.lines() {
        assert_eq!(invocation, expected, "{path:?}");
    }
    if let Some(count) = expected_count {
        assert_eq!(log.lines().count(), count, "{path:?}");
    }
}

#[test]
fn aliases_deliver_exact_argv_and_remove_only_the_stale_effect() {
    let fixture = fixture_with_task_profile();
    let first = "first note with \"quotes\"";
    let second = "second  note with 'quotes'";
    let keep = task_include("second", "effect-b", "tool:b", second);
    write_root(
        &fixture,
        &[
            task_include("first", "effect-a", "tool:a", first),
            keep.clone(),
        ],
    );

    let before = fixture.snapshot();
    run(&fixture, "validate", &[], 0);
    let list = fixture.run(&["resource", "list", "--config", CONFIG, "--format", "json"]);
    assert_eq!(list.status.code(), Some(0), "{}", text(&list));
    let list: Value = serde_json::from_slice(&list.stdout).unwrap();
    let resources = list["resources"].as_array().unwrap();
    let identities: Vec<_> = resources
        .iter()
        .map(|entry| {
            (
                entry["resource_id"].as_str().unwrap(),
                entry["effect_key"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        identities,
        [("base/first/job", "tool:a"), ("base/second/job", "tool:b")]
    );
    assert_eq!(fixture.snapshot(), before);

    run(&fixture, "apply", APPLY, 0);
    let applied_state = read_state(&fixture);
    assert!(applied_state["active_operation"].is_null());
    for (id, key) in identities {
        assert_eq!(applied_state["resources"][id]["effect"]["effect_key"], key);
    }
    let plan = run_output(
        &fixture,
        "plan",
        &["--allow-observe", "--format", "json"],
        0,
    );
    let plan: Value = serde_json::from_slice(&plan.stdout).unwrap();
    assert_eq!(plan["executable"], true);
    assert_eq!(
        plan["actions"],
        json!([
            {"kind": "noop", "reason": "already_satisfied", "resource_id": "base/first/job", "target_paths": []},
            {"kind": "noop", "reason": "already_satisfied", "resource_id": "base/second/job", "target_paths": []}
        ])
    );
    assert_eq!(read_state(&fixture), applied_state);
    for (effect, note) in [("effect-a", first), ("effect-b", second)] {
        assert_invocations(&fixture, effect, "observe", note, None);
        assert_invocations(&fixture, effect, "apply", note, Some(1));
        assert_invocations(&fixture, effect, "remove", note, Some(0));
        assert_eq!(
            fs::read(fixture.root.join("home").join(effect)).unwrap(),
            b"applied"
        );
    }

    let stale_observe_log = fixture.root.join("home/effect-a.observe.argv");
    let stale_observations = fs::read(&stale_observe_log).unwrap();
    write_root(&fixture, &[keep]);
    run(&fixture, "apply", APPLY, 0);
    let after_removal = fs::read(stale_observe_log).unwrap();
    assert!(after_removal.starts_with(&stale_observations));
    assert!(after_removal.len() > stale_observations.len());
    assert_invocations(&fixture, "effect-a", "observe", first, None);
    assert_invocations(&fixture, "effect-b", "observe", second, None);
    assert_invocations(&fixture, "effect-a", "apply", first, Some(1));
    assert_invocations(&fixture, "effect-b", "apply", second, Some(1));
    assert_invocations(&fixture, "effect-a", "remove", first, Some(1));
    assert_invocations(&fixture, "effect-b", "remove", second, Some(0));
    assert!(!fixture.root.join("home/effect-a").exists());
    assert_eq!(
        fs::read(fixture.root.join("home/effect-b")).unwrap(),
        b"applied"
    );
    let mut expected_state = applied_state;
    expected_state["resources"]
        .as_object_mut()
        .unwrap()
        .remove("base/first/job")
        .unwrap();
    assert_eq!(read_state(&fixture), expected_state);
}

#[test]
fn changed_arguments_or_key_block_the_same_applied_id() {
    let fixture = fixture_with_task_profile();
    let original = task_include("same", "effect-a", "tool:a", "original");
    write_root(&fixture, std::slice::from_ref(&original));
    run(&fixture, "apply", APPLY, 0);

    for (binding, new_value) in [("apply-note", "different argument"), ("key", "tool:b")] {
        let mut changed = original.clone();
        changed["with"][binding] = json!(new_value);
        write_root(&fixture, &[changed]);
        let before = fixture.snapshot();
        for (command, flags) in [
            ("plan", &["--allow-observe"][..]),
            ("apply", APPLY),
            ("apply", &["--yes"]),
        ] {
            let report = run(&fixture, command, flags, 2);
            assert_contains(&report, &["base/same/job", "DefinitionChanged"]);
            assert!(
                !report.contains("Task observations requesting permission"),
                "{report}"
            );
            assert_eq!(fixture.snapshot(), before, "{binding} {command} {flags:?}");
        }
    }
}

#[test]
fn effect_key_collision_blocks_desired_and_stale_known_until_separate_removal() {
    let fixture = fixture_with_task_profile();
    let old = task_include("old", "shared-effect", "tool:shared", "old argument");
    let new = task_include("new", "shared-effect", "tool:shared", "new argument");
    seed_apply_lock(&fixture);
    let assert_blocked = || {
        let before = fixture.snapshot();
        for (command, flags) in [("plan", &["--allow-observe"][..]), ("apply", APPLY)] {
            let report = run(&fixture, command, flags, 2);
            assert_contains(
                &report,
                &[
                    "task effect key tool:shared",
                    "base/old/job",
                    "base/new/job",
                ],
            );
            assert_eq!(fixture.snapshot(), before, "{command}");
        }
    };

    write_root(&fixture, &[old.clone(), new.clone()]);
    assert_blocked();
    write_root(&fixture, &[old]);
    run(&fixture, "apply", APPLY, 0);
    assert!(read_state(&fixture)["active_operation"].is_null());
    write_root(&fixture, std::slice::from_ref(&new));
    assert_blocked();

    write_root(&fixture, &[]);
    let removed = run(&fixture, "apply", APPLY, 0);
    assert_contains(&removed, &["remove_task", "base/old/job"]);
    assert_invocations(&fixture, "shared-effect", "remove", "old argument", Some(1));
    assert!(!fixture.root.join("home/shared-effect").exists());
    assert_eq!(read_state(&fixture)["resources"], json!({}));

    write_root(&fixture, &[new]);
    let applied = run(&fixture, "apply", APPLY, 0);
    assert_contains(&applied, &["run_task", "base/new/job"]);
    assert_eq!(
        fs::read(fixture.root.join("home/shared-effect")).unwrap(),
        b"applied"
    );
    let state = read_state(&fixture);
    assert!(state["active_operation"].is_null());
    assert_eq!(state["resources"].as_object().unwrap().len(), 1);
    assert_eq!(
        state["resources"]["base/new/job"]["effect"]["effect_key"],
        "tool:shared"
    );
}

fn seed_apply_lock(fixture: &Fixture) {
    fs::write(fixture.root.join("state/loadout/state.lock"), b"").unwrap();
}

#[test]
fn remove_only_nul_binding_is_rejected_before_first_apply() {
    let fixture = fixture_with_task_profile();
    let mut include = task_include("bad", "effect", "tool:bad", "valid argument");
    include["with"]["remove-note"] = json!("bad\0argument");
    write_root(&fixture, &[include]);
    let before = fixture.snapshot();
    let report = run(&fixture, "validate", &[], 2);
    assert_contains(
        &report,
        &["properties.remove.run.process.arguments[4]", "NUL"],
    );
    assert_eq!(fixture.snapshot(), before);

    seed_apply_lock(&fixture);
    let before_apply = fixture.snapshot();
    let report = run(&fixture, "apply", APPLY, 2);
    assert_contains(
        &report,
        &[
            "base/bad/job",
            "properties.remove.run.process.arguments[4]",
            "NUL",
        ],
    );
    assert_eq!(fixture.snapshot(), before_apply);
}

#[test]
fn invalid_literal_keys_fail_discovery_even_outside_the_selected_root() {
    let fixture = Fixture::new();
    fixture.profile("base", CURRENT_MANAGED_GENERATION);
    let include = task_include("unused", "effect", "tool:valid", "note");
    let mut resource = task_resource(&fixture, Some(&include["with"]));
    let write_unused = |resource: &Value| {
        write_profile(
            &fixture,
            "unused",
            &json!({"schema_version": CURRENT_MANAGED_GENERATION, "id": "unused", "resources": {"job": resource}}),
        );
    };
    write_unused(&resource);
    let before = fixture.snapshot();
    run(&fixture, "validate", &["base"], 0);
    assert_eq!(fixture.snapshot(), before);

    for key in [String::new(), "é".repeat(257)] {
        resource["properties"]["effect_key"] = json!(key);
        write_unused(&resource);
        let before = fixture.snapshot();
        let report = run(&fixture, "validate", &["base"], 2);
        assert_contains(
            &report,
            &["unused.yaml", "effect_key must contain 1 to 256 characters"],
        );
        assert_eq!(fixture.snapshot(), before);
    }
}

#[test]
fn invalid_task_argument_reference_stops_apply_before_prior_recovery() {
    let fixture = fixture_with_task_profile();
    let old_include = task_include("old", "old-effect", "tool:old", "old argument");
    let mut old = task_resource(&fixture, Some(&old_include["with"]));
    old["properties"].as_object_mut().unwrap().remove("remove");
    old["properties"]["persistent"] = json!(true);
    profile(&fixture, json!({"old": old}));
    run(&fixture, "apply", APPLY, 0);
    let mut state = read_state(&fixture);
    state["active_operation"] = running_release_operation(&state["resources"]["base/old"]);
    fs::write(
        fixture.root.join(STATE),
        serde_json::to_vec(&state).unwrap(),
    )
    .unwrap();

    let include = task_include("new", "new-effect", "tool:new", "new argument");
    write_root(&fixture, &[include]);
    let valid_tool = task_profile(&fixture);
    for (reference, diagnostics) in [
        (
            json!({"parameter": "remove-note", "extra": true}),
            &["tool.yaml", "did not match any variant"][..],
        ),
        (
            json!({"parameter": "missing-remove-note"}),
            &[
                "profile tool instance base/new",
                "properties.remove.run.process.arguments",
                "references undeclared parameter missing-remove-note",
            ][..],
        ),
    ] {
        let mut invalid_tool = valid_tool.clone();
        invalid_tool["resources"]["job"]["properties"]["remove"]["run"]["process"]["arguments"]
            [4] = reference;
        write_profile(&fixture, "tool", &invalid_tool);
        let before = fixture.snapshot();
        let report = run(&fixture, "validate", &[], 2);
        assert_contains(&report, diagnostics);
        assert_eq!(fixture.snapshot(), before);
        let report = run(&fixture, "apply", APPLY, 2);
        assert_contains(&report, diagnostics);
        assert!(!report.contains("prior operation recovery"), "{report}");
        assert_eq!(fixture.snapshot(), before);
    }

    write_profile(&fixture, "tool", &valid_tool);
    write_root(&fixture, &[]);
    let report = run(&fixture, "apply", APPLY, 0);
    assert_contains(&report, &["prior operation recovery: interrupted-release"]);
    let state = read_state(&fixture);
    assert!(state["active_operation"].is_null());
    assert_eq!(state["resources"], json!({}));
    assert!(fixture.root.join("home/old-effect").is_file());
}

#[test]
fn literal_to_reference_keeps_known_artifact_and_saved_observe_approval() {
    let fixture = fixture_with_task_profile();
    let include = task_include("tool", "effect", "tool:key", "argument with \"quotes\"");
    let literal = task_resource(&fixture, Some(&include["with"]));
    let literal_profile = json!({
        "schema_version": CURRENT_MANAGED_GENERATION, "id": "tool",
        "resources": {"job": literal}
    });
    let parameterized_path = fixture.root.join(PROFILES).join("tool.yaml");
    let parameterized_bytes = fs::read(&parameterized_path).unwrap();
    write_profile(&fixture, "tool", &literal_profile);
    let mut literal_include = include.clone();
    literal_include.as_object_mut().unwrap().remove("with");
    write_root(&fixture, &[literal_include]);
    run(&fixture, "apply", APPLY, 0);

    let before_state = read_state(&fixture);
    let id = "base/tool/job";
    let known = &before_state["resources"][id];
    let effect = &known["effect"];
    let runtime = fixture.root.join("runtime-config/loadout/loadout.yaml");
    fs::create_dir_all(runtime.parent().unwrap()).unwrap();
    let approval = json!({"schema_version": 2, "task_observe_approvals": [{
        "environment_config": effect["environment_config"],
        "resource_id": id, "observe_hash": effect["observe_hash"]
    }]});

    let before = fixture.snapshot();
    let denied = run(&fixture, "plan", &[], 2);
    assert_contains(&denied, &["Unobserved"]);
    assert_eq!(fixture.snapshot(), before);

    fs::write(&runtime, serde_yaml::to_string(&approval).unwrap()).unwrap();
    fs::write(parameterized_path, parameterized_bytes).unwrap();
    write_root(&fixture, &[include]);
    let before = fixture.snapshot();
    let report = run(&fixture, "plan", &[], 0);
    assert_contains(&report, &["No changes."]);
    let report = run(&fixture, "apply", &["--yes"], 0);
    assert_contains(&report, &["No changes."]);
    let observed = Path::new("home/effect.observe.argv");
    let mut after = fixture.snapshot();
    let before_log = &before[observed];
    let after_log = after
        .insert(observed.to_owned(), before_log.clone())
        .unwrap();
    assert!(after_log.starts_with(before_log) && after_log.len() > before_log.len());
    assert_eq!(after, before);
    assert_invocations(
        &fixture,
        "effect",
        "observe",
        "argument with \"quotes\"",
        None,
    );
    assert_eq!(read_state(&fixture), before_state);
}

#[test]
fn parameterized_tasks_use_schema_seven_inventory_and_fail_schema_six_reverse_proof() {
    let fixture = fixture_with_task_profile();
    let include = task_include("tool", "effect", "tool:key", "note");
    write_root(&fixture, &[include]);
    fixture.state(7);
    let root_profile = fixture.root.join(PROFILES).join("base.yaml");
    let mut root: Value = serde_yaml::from_slice(&fs::read(root_profile).unwrap()).unwrap();
    root["schema_version"] = json!(7);
    write_profile(&fixture, "base", &root);
    fixture.profile("legacy", 6);
    let mut valid_tool = task_profile(&fixture);
    valid_tool["schema_version"] = json!(7);
    let mut invalid_tool = valid_tool.clone();
    invalid_tool["resources"]["job"]["properties"]["apply"]["run"]["process"]["arguments"][4] =
        json!({"parameter": "missing-apply-note"});
    write_profile(&fixture, "tool", &invalid_tool);
    let flags = &["--to-schema", "7", "--yes"];
    let before = fixture.snapshot();
    let report = run(&fixture, "migrate", flags, 1);
    assert_contains(
        &report,
        &[
            "profile tool instance base/tool",
            "properties.apply.run.process.arguments",
            "references undeclared parameter missing-apply-note",
        ],
    );
    assert_eq!(fixture.snapshot(), before);

    write_profile(&fixture, "tool", &valid_tool);
    let mut expected = fixture.snapshot();
    run(&fixture, "migrate", flags, 0);
    let legacy = PathBuf::from(PROFILES).join("legacy.yaml");
    expected.insert(
        legacy.clone(),
        b"schema_version: 7\nid: legacy\nresources: {}\n".to_vec(),
    );
    assert_eq!(
        fixture.snapshot(),
        expected,
        "only {legacy:?} should be migrated"
    );

    fixture.state(6);
    let before = fixture.snapshot();
    let report = run(&fixture, "migrate", flags, 1);
    assert_contains(
        &report,
        &["schema-6 resource", "job", "must have type: file"],
    );
    assert_eq!(fixture.snapshot(), before);
}
