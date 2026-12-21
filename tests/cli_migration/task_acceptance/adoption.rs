use super::*;

fn terminal(fixture: &Fixture, config: &str, args: &[&str]) -> child::Terminal {
    let mut command = fixture.command();
    command.args(["adopt", "--config", config]).args(args);
    child::Terminal::start(command, &fixture.root, true, true)
}

fn assert_terminal(terminal: child::Terminal, status: i32) -> (String, String) {
    let (output, transcript) = terminal.finish();
    assert_eq!(
        output.status.code(),
        Some(status),
        "{transcript}\n{}",
        text(&output)
    );
    (String::from_utf8(output.stdout).unwrap(), transcript)
}

fn effect_task(fixture: &Fixture, effect: &str, log: &str) -> Value {
    let observe = format!("printf o >> {log}; test -f {effect}");
    let apply = format!("touch applied {effect}");
    task(fixture, (&observe, &[]), (&apply, &[]))
}

#[test]
fn permanent_and_saved_approval_are_separate_from_adoption_and_persistent_release() {
    let fixture = Fixture::new();
    fixture.state(CURRENT_MANAGED_GENERATION);
    profile(
        &fixture,
        json!({"job": effect_task(&fixture, "effect", "observes")}),
    );
    fs::write(fixture.root.join("home/effect"), b"pre-existing").unwrap();

    let mut denied = terminal(&fixture, CONFIG, &["base/job"]);
    denied.wait_for_prompt("Allow observations?");
    denied.answer(b"deny\n");
    let (_, transcript) = assert_terminal(denied, 2);
    assert!(transcript.contains("permission is required"));
    assert!(!fixture.root.join("home/observes").exists());

    let before = fixture.snapshot();
    let mut cancelled = terminal(&fixture, CONFIG, &["base/job"]);
    cancelled.wait_for_prompt("Allow observations?");
    cancelled.answer(b"always\n");
    cancelled.wait_for_prompt("Adopt these resources?");
    // EOF at the adoption prompt is an independent cancellation.
    cancelled.answer(b"\x04");
    let (_, transcript) = assert_terminal(cancelled, 2);
    assert!(
        transcript.contains("confirmation not granted"),
        "{transcript}"
    );
    let mut after = fixture.snapshot();
    let runtime = after
        .remove(Path::new("runtime-config/loadout/loadout.yaml"))
        .unwrap();
    assert_eq!(
        serde_yaml::from_slice::<Value>(&runtime).unwrap()["task_observe_approvals"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(after.remove(Path::new("home/observes")).unwrap(), b"o");
    for directory in ["runtime-config/loadout", "runtime-config"] {
        assert_eq!(after.remove(Path::new(directory)).unwrap(), b"directory");
    }
    assert_eq!(after, before);

    let mut accepted = terminal(&fixture, CONFIG, &["base/job"]);
    accepted.wait_for_prompt("Adopt these resources?");
    accepted.answer(b"yes\n");
    let (out, transcript) = assert_terminal(accepted, 0);
    assert!(!transcript.contains("Allow observations?"), "{transcript}");
    assert_contains(
        &out,
        &["adopted 1 resource(s)", "persistent", "effect provenance"],
    );
    assert_eq!(
        fs::read(fixture.root.join("home/observes")).unwrap(),
        b"ooo"
    );
    assert!(!fixture.root.join("home/applied").exists());
    let known = fixture.run(&["resource", "list", "--known", "--format", "json"]);
    assert_eq!(known.status.code(), Some(0), "{}", text(&known));
    let report: Value = serde_json::from_slice(&known.stdout).unwrap();
    assert_eq!(report["format_version"], 3);
    assert_eq!(report["resources"][0]["origin"], "adoption");
    assert!(report["resources"][0].get("resolution_id").is_none());
    assert_contains(
        &run(&fixture, "plan", &["--verbose"], 0),
        &["noop base/job"],
    );

    profile(&fixture, json!({}));
    assert_contains(&run(&fixture, "apply", &["--yes"], 0), &["release_task"]);
    assert_eq!(
        fs::read(fixture.root.join("home/effect")).unwrap(),
        b"pre-existing"
    );
    let state: Value =
        serde_json::from_slice(&fs::read(fixture.root.join(STATE)).unwrap()).unwrap();
    assert!(state["resources"].as_object().unwrap().is_empty());
    assert!(state["active_operation"].is_null());
}

#[test]
fn unchanged_known_prerequisite_uses_recorded_observe_and_is_reverified() {
    let fixture = Fixture::new();
    fixture.state(CURRENT_MANAGED_GENERATION);
    let first = effect_task(&fixture, "first", "first-log");
    let mut second = effect_task(&fixture, "second", "second-log");
    second["depends_on"] = json!(["first"]);
    profile(&fixture, json!({"first": first, "second": second}));
    fs::write(fixture.root.join("home/first"), b"external").unwrap();
    fs::write(fixture.root.join("home/second"), b"external").unwrap();

    let mut initial = terminal(&fixture, CONFIG, &["--allow-observe", "base/first"]);
    initial.wait_for_prompt("Adopt these resources?");
    initial.answer(b"y\n");
    assert_terminal(initial, 0);
    let before = fs::read(fixture.root.join(STATE)).unwrap();
    fs::copy(
        fixture.root.join("portable/config.yaml"),
        fixture.root.join("portable/alternate.yaml"),
    )
    .unwrap();

    let mut adoption = terminal(&fixture, "../portable/alternate.yaml", &["base/second"]);
    adoption.wait_for_prompt("Allow observations?");
    adoption.answer(b"once\n");
    adoption.wait_for_prompt("Adopt these resources?");
    fs::rename(
        fixture.root.join("home/first"),
        fixture.root.join("home/first-drifted"),
    )
    .unwrap();
    adoption.answer(b"yes\n");
    let (_, transcript) = assert_terminal(adoption, 2);
    assert_contains(
        &transcript,
        &[
            "base/first |",
            "base/second |",
            "portable/config.yaml",
            "portable/alternate.yaml",
            "base/first (known-to-actual): Unsatisfied",
            "adoption rejected",
        ],
    );
    assert_eq!(fs::read(fixture.root.join(STATE)).unwrap(), before);
    assert_eq!(
        fs::read(fixture.root.join("home/first-log")).unwrap(),
        b"oooo"
    );
    assert_eq!(
        fs::read(fixture.root.join("home/second-log")).unwrap(),
        b"oo"
    );
    assert!(!fixture.root.join("home/applied").exists());
    assert!(
        !fixture
            .root
            .join("runtime-config/loadout/loadout.yaml")
            .exists()
    );
}

#[test]
fn changed_approval_triple_never_launches_the_new_observe() {
    let fixture = Fixture::new();
    fixture.state(CURRENT_MANAGED_GENERATION);
    profile(
        &fixture,
        json!({"job": effect_task(&fixture, "effect", "previous-log")}),
    );
    fs::write(fixture.root.join("home/effect"), b"external").unwrap();
    let state = fs::read(fixture.root.join(STATE)).unwrap();
    let mut adoption = terminal(&fixture, CONFIG, &["base/job"]);
    adoption.wait_for_prompt("Allow observations?");
    adoption.answer(b"once\n");
    adoption.wait_for_prompt("Adopt these resources?");
    profile(
        &fixture,
        json!({"job": effect_task(&fixture, "effect", "new-log")}),
    );
    adoption.answer(b"y\n");
    let (_, transcript) = assert_terminal(adoption, 2);
    assert!(
        transcript.contains("confirmed adoption premises changed"),
        "{transcript}"
    );
    assert_eq!(
        fs::read(fixture.root.join("home/previous-log")).unwrap(),
        b"o"
    );
    assert!(!fixture.root.join("home/new-log").exists());
    assert!(!fixture.root.join("home/applied").exists());
    assert_eq!(fs::read(fixture.root.join(STATE)).unwrap(), state);
}

#[test]
fn capture_and_failed_observe_cannot_register_task_ownership() {
    for (what, script) in [
        ("capture", "touch observed"),
        ("unsatisfied", "touch observed; exit 1"),
        ("error", "touch observed; exit 3"),
    ] {
        let fixture = Fixture::new();
        fixture.state(CURRENT_MANAGED_GENERATION);
        let state = fs::read(fixture.root.join(STATE)).unwrap();
        let mut job = task(&fixture, (script, &[]), ("touch applied", &[]));
        if what == "capture" {
            job["properties"]["apply"]["capture"] = json!({
                "token": {"source": "stdout_json", "pointer": "/token", "type": "string", "secret": false, "max_bytes": 128},
            });
        }
        profile(&fixture, json!({"job": job}));
        let (_, transcript) = assert_terminal(
            terminal(&fixture, CONFIG, &["--allow-observe", "base/job"]),
            2,
        );
        assert!(
            !transcript.contains("Adopt these resources?"),
            "{transcript}"
        );
        assert_contains(
            &transcript,
            &[match what {
                "capture" => "capture fields",
                "unsatisfied" => "Unsatisfied",
                _ => "CommandError",
            }],
        );
        assert_eq!(
            fixture.root.join("home/observed").exists(),
            what != "capture"
        );
        assert!(!fixture.root.join("home/applied").exists());
        assert_eq!(fs::read(fixture.root.join(STATE)).unwrap(), state);
    }
}

#[test]
fn active_operation_rejects_before_any_adoption_observe_or_approval() {
    let fixture = Fixture::new();
    fixture.state(CURRENT_MANAGED_GENERATION);
    let job = task(
        &fixture,
        ("touch ran-observe; exit 1", &[]),
        ("exit 1", &[]),
    );
    profile(&fixture, json!({"job": job}));
    run(&fixture, "apply", &["--yes", "--allow-observe"], 1);
    assert!(!serde_json::from_slice::<Value>(&fs::read(fixture.root.join(STATE)).unwrap()).unwrap()["active_operation"].is_null());
    profile(
        &fixture,
        json!({"candidate": effect_task(&fixture, "ready", "new-observe")}),
    );
    fs::write(fixture.root.join("home/ready"), b"existing").unwrap();
    let before = fixture.snapshot();
    let (_, transcript) = assert_terminal(terminal(&fixture, CONFIG, &["base/candidate"]), 2);
    assert!(transcript.contains("active operation"), "{transcript}");
    assert!(!transcript.contains("Allow observations?"), "{transcript}");
    assert_eq!(fixture.snapshot(), before);
}

#[test]
fn adopted_removable_tasks_withdraw_in_reverse_order() {
    let fixture = Fixture::new();
    fixture.state(CURRENT_MANAGED_GENERATION);
    let removable = |effect, log, remove_script| {
        let mut job = effect_task(&fixture, effect, log);
        let properties = job["properties"].as_object_mut().unwrap();
        properties.remove("persistent");
        let mut remove = properties["apply"].clone();
        remove["run"]["process"]["arguments"] = json!(["-c", remove_script]);
        properties.insert("remove".into(), remove);
        job
    };
    let first = removable(
        "first",
        "first-log",
        "test ! -e second && printf first >> removal-order && rm first",
    );
    let mut second = removable(
        "second",
        "second-log",
        "test -f first && printf second >> removal-order && rm second",
    );
    second["depends_on"] = json!(["first"]);
    profile(&fixture, json!({"first": first, "second": second}));
    for name in ["first", "second"] {
        fs::write(fixture.root.join("home").join(name), b"existing").unwrap();
    }

    let mut adoption = terminal(
        &fixture,
        CONFIG,
        &["--allow-observe", "base/second", "base/first"],
    );
    adoption.wait_for_prompt("Adopt these resources?");
    adoption.answer(b"y\n");
    let (out, _) = assert_terminal(adoption, 0);
    assert_contains(
        &out,
        &[
            "adopted 2 resource(s)",
            "declared remove",
            "base/first -> base/second",
        ],
    );
    assert!(!fixture.root.join("home/applied").exists());
    assert!(!fixture.root.join("home/removal-order").exists());

    profile(&fixture, json!({}));
    run(&fixture, "apply", &["--yes", "--allow-observe"], 0);
    assert_eq!(
        fs::read(fixture.root.join("home/removal-order")).unwrap(),
        b"secondfirst"
    );
    assert!(!fixture.root.join("home/first").exists());
    assert!(!fixture.root.join("home/second").exists());
    let state: Value =
        serde_json::from_slice(&fs::read(fixture.root.join(STATE)).unwrap()).unwrap();
    assert!(state["resources"].as_object().unwrap().is_empty());
    assert_eq!(
        state["applied_lifecycle_topology"],
        json!({"current": [], "historical": []})
    );
}
