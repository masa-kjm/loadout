use super::*;
use serde_json::{Value, json};

#[path = "task_parameters.rs"]
mod task_parameters;
#[path = "task_update.rs"]
mod task_update;

const CONFIG: &str = "../portable/config.yaml";
const STATE: &str = "state/loadout/state.json";
const TASK_TIMEOUT_SECONDS: u64 = 15;
const TIMEOUT_TEST_SECONDS: u64 = 1;

fn task(fixture: &Fixture, observe: (&str, &[&str]), apply: (&str, &[&str])) -> Value {
    #[cfg(unix)]
    let process = |(unix, _windows): (&str, &[&str])| json!({"executable": "/bin/sh", "arguments": ["-c", unix]});
    #[cfg(windows)]
    let process = |(_unix, windows): (&str, &[&str])| json!({"executable": task_process(fixture), "arguments": windows});
    let execution = |script, timeout_seconds| {
        json!({
            "run": {"process": process(script)},
            "working_directory": fixture.root.join("home"),
            "inherit_env": [],
            "timeout_seconds": timeout_seconds,
        })
    };
    json!({
        "type": "task",
        "properties": {
            "observe": execution(observe, TASK_TIMEOUT_SECONDS),
            "apply": execution(apply, TASK_TIMEOUT_SECONDS),
            "persistent": true
        }
    })
}

fn task_process(fixture: &Fixture) -> PathBuf {
    use std::{sync::OnceLock, time::Duration};

    static EXECUTABLE: OnceLock<Vec<u8>> = OnceLock::new();
    let executable_name = format!("task-process{}", std::env::consts::EXE_SUFFIX);
    let bytes = EXECUTABLE.get_or_init(|| {
        let build = Fixture::new();
        let output = build.root.join(&executable_name);
        let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/support/task_process.rs");
        let mut command = Command::new(rustc);
        command.current_dir(&build.root).arg("--edition=2024");
        if cfg!(windows) {
            command.args(["-C", "target-feature=+crt-static"]);
        }
        command.arg(source).arg("-o").arg(&output);
        let result = child::run_with_deadline(command, &build.root, Duration::from_secs(60));
        assert!(result.status.success(), "{}", text(&result));
        fs::read(output).unwrap()
    });
    let path = fixture.root.join(executable_name);
    if !path.exists() {
        fs::write(&path, bytes).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        }
    }
    path
}

fn profile(fixture: &Fixture, resources: Value) {
    fs::write(
        fixture.root.join("portable/profiles/base.yaml"),
        serde_yaml::to_string(&json!({"schema_version": CURRENT_MANAGED_GENERATION, "id": "base", "resources": resources}))
            .unwrap(),
    )
    .unwrap();
}

fn run(fixture: &Fixture, command: &str, flags: &[&str], expected: i32) -> String {
    text(&run_output(fixture, command, flags, expected))
}

fn run_output(fixture: &Fixture, command: &str, flags: &[&str], expected: i32) -> Output {
    let mut args = vec![command];
    if !matches!(command, "diff" | "resolve") {
        args.extend(["--config", CONFIG]);
    }
    args.extend_from_slice(flags);
    let output = fixture.run(&args);
    assert_eq!(
        output.status.code(),
        Some(expected),
        "{args:?}\n{}",
        text(&output)
    );
    output
}

fn assert_contains(report: &str, needles: &[&str]) {
    for needle in needles {
        assert!(report.contains(needle), "missing {needle:?}\n{report}");
    }
}

fn empty_task_topology_delta() -> Value {
    json!({
        "add_current_direct": [], "remove_current_direct": [],
        "add_historical_direct": [], "remove_historical_direct": [],
        "add_current_barriers": [], "remove_current_barriers": [],
        "add_historical_barriers": [], "remove_historical_barriers": [],
        "advance_current_barriers": [], "advance_historical_barriers": [],
        "replace_current_barriers": [], "replace_historical_barriers": []
    })
}

#[test]
fn ordinary_apply_keeps_known_and_saved_approval_after_update_declaration_edits() {
    let fixture = Fixture::new();
    fixture.state(CURRENT_MANAGED_GENERATION);
    fs::create_dir(fixture.root.join("portable/store")).unwrap();
    let config = fixture.root.join("portable/config.yaml");
    let config_text = fs::read_to_string(&config).unwrap();
    fs::write(
        config,
        config_text.replace(
            "stores: {}",
            "stores: {updates: {type: local, properties: {path: store}}}",
        ),
    )
    .unwrap();
    let job = task(
        &fixture,
        ("test -f effect", &["exists", "effect"]),
        ("printf applied >> effect", &["append", "effect", "applied"]),
    );
    profile(&fixture, json!({"job": job}));
    run(&fixture, "apply", &["--yes", "--allow-observe"], 0);
    let state = fs::read(fixture.root.join(STATE)).unwrap();
    let document: Value = serde_json::from_slice(&state).unwrap();
    assert!(document["active_operation"].is_null());
    let effect = &document["resources"]["base/job"]["effect"];
    let runtime = fixture.root.join("runtime-config/loadout/loadout.yaml");
    fs::create_dir_all(runtime.parent().unwrap()).unwrap();
    fs::write(
        runtime,
        serde_yaml::to_string(&json!({
            "schema_version": 2,
            "task_observe_approvals": [{
                "environment_config": effect["environment_config"],
                "resource_id": "base/job",
                "observe_hash": effect["observe_hash"],
            }]
        }))
        .unwrap(),
    )
    .unwrap();

    let launch_marker = (
        "printf updated > update-launched",
        &["write", "update-launched", "updated"][..],
    );
    let probe = task(&fixture, launch_marker, launch_marker);
    let runnable = probe["properties"]["apply"].clone();
    let unavailable = json!({
        "run": {"script": {
            "source": {"store": "updates", "path": "missing.sh"},
            "helpers": [{"store": "updates", "path": "missing-helper.sh"}],
            "interpreter": {"executable": "missing-interpreter", "arguments": []},
            "arguments": []
        }},
        "working_directory": fixture.root.join("missing-workdir"),
        "inherit_env": ["LOADOUT_TEST_MISSING_UPDATE_ENV"]
    });
    for (edit, update) in [
        ("add", Some(runnable)),
        ("edit", Some(unavailable)),
        ("remove", None),
    ] {
        let mut edited = job.clone();
        if let Some(update) = update {
            edited["properties"]["update"] = update;
        }
        profile(&fixture, json!({"job": edited}));
        let before = fixture.snapshot();
        let report = run(&fixture, "apply", &["--yes"], 0);
        assert_contains(&report, &["No changes. Already satisfied: 1"]);
        assert!(!report.contains("Allow observations?"), "{edit}: {report}");
        assert_eq!(fixture.snapshot(), before, "{edit}");
        assert_eq!(fs::read(fixture.root.join(STATE)).unwrap(), state, "{edit}");
        assert!(
            !fixture.root.join("home/update-launched").exists(),
            "{edit}"
        );
    }
    assert_eq!(
        fs::read(fixture.root.join("home/effect")).unwrap(),
        b"applied"
    );
}

#[test]
fn configuration_commands_accept_task_profiles_without_running_them() {
    let fixture = Fixture::new();
    let script: (&str, &[&str]) = (
        "printf launched > task-launched; exit 1",
        &["write", "task-launched", "launched", "exit", "1"],
    );
    profile(&fixture, json!({"job": task(&fixture, script, script)}));

    let runtime = fixture.run(&["config", "path", "--system"]);
    assert_eq!(runtime.status.code(), Some(0), "{}", text(&runtime));
    let runtime = PathBuf::from(String::from_utf8(runtime.stdout).unwrap().trim());
    let runtime = runtime.strip_prefix(&fixture.root).unwrap();
    fs::create_dir_all(fixture.root.join(runtime.parent().unwrap())).unwrap();

    let before = fixture.snapshot();
    run(&fixture, "validate", &[], 0);
    let output = fixture.run(&["config", "list", "--config", CONFIG]);
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
    assert_eq!(fixture.snapshot(), before);

    let output = fixture.run(&["config", "use", CONFIG, "--yes"]);
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
    let mut after = fixture.snapshot();
    let saved: Value = serde_yaml::from_slice(&after.remove(runtime).unwrap()).unwrap();
    assert_eq!(saved["schema_version"], 2);
    assert_eq!(
        saved["config_path"],
        fixture
            .root
            .join("portable")
            .join("config.yaml")
            .to_str()
            .unwrap()
    );
    assert_eq!(after, before);

    let before = fixture.snapshot();
    let output = fixture.run(&["config", "list"]);
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
    assert_eq!(fixture.snapshot(), before);

    let config = fixture.root.join("portable/config.yaml");
    let without_default = fs::read_to_string(&config)
        .unwrap()
        .replace("default_profile: base\n", "");
    fs::write(config, without_default).unwrap();
    let before = fixture.snapshot();
    let output = fixture.run(&["config", "list"]);
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
    assert_eq!(fixture.snapshot(), before);
}

#[test]
fn mixed_resource_lists_report_task_and_file_facts_without_observation() {
    let fixture = Fixture::new();
    fixture.state(CURRENT_MANAGED_GENERATION);
    fs::create_dir(fixture.root.join("store")).unwrap();
    fs::write(fixture.root.join("store/source"), b"source bytes").unwrap();
    fs::write(
        fixture.root.join("portable/config.yaml"),
        "schema_version: 2\ndefault_profile: base\nprofile_discovery: {paths: [profiles]}\nstores: {files: {type: local, properties: {path: ../store}}}\n",
    )
    .unwrap();
    let mut job = task(
        &fixture,
        (
            "printf observed >> observed; test -f effect",
            &["write", "observed", "observed", "exists", "effect"],
        ),
        (
            "printf done > effect",
            &["write", "effect", "done", "exit", "0"],
        ),
    );
    job["properties"]["effect_key"] = json!("list-test");
    profile(
        &fixture,
        json!({
            "a-job": job,
            "z-copy": {
                "type": "file",
                "properties": {
                    "kind": "file", "operation": "copy",
                    "source": {"store": "files", "path": "source"}, "target": "~/copied",
                },
            },
        }),
    );

    let list = |args: &[&str], view: &str| {
        let before = fixture.snapshot();
        let implicit = fixture.run(args);
        let explicit = fixture.run(&[args, &["--format", "text"]].concat());
        assert_eq!(implicit.status.code(), Some(0), "{}", text(&implicit));
        assert_eq!(explicit.status.code(), Some(0), "{}", text(&explicit));
        assert_eq!(implicit.stdout, explicit.stdout);
        assert!(implicit.stderr.is_empty());
        assert!(explicit.stderr.is_empty());
        let lines = std::str::from_utf8(&implicit.stdout).unwrap();
        assert!(
            lines.find("base/a-job: task").unwrap() < lines.find("base/z-copy: file copy").unwrap()
        );

        let output = fixture.run(&[args, &["--format", "json"]].concat());
        assert_eq!(output.status.code(), Some(0), "{}", text(&output));
        assert!(output.stderr.is_empty());
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["format_version"], FORMAT_VERSION);
        assert_eq!(report["view"], view);
        let resources = report["resources"].as_array().unwrap();
        assert_eq!(resources.len(), 2);
        assert_eq!(resources[1]["resource_id"], "base/z-copy");
        assert_eq!(resources[1]["kind"], "file_copy");
        assert_eq!(fixture.snapshot(), before);
        resources[0].clone()
    };

    let desired = list(&["resource", "list", "--config", CONFIG], "desired");
    let hash = desired["definition_hash"].as_str().unwrap();
    assert_eq!(
        desired,
        json!({
            "resource_id": "base/a-job", "kind": "task", "definition_hash": hash,
            "effect_key": "list-test", "phase": null, "depends_on": [],
        }),
    );
    assert!(!fixture.root.join("home/observed").exists());

    run(&fixture, "apply", &["--yes", "--allow-observe"], 0);
    let state: Value =
        serde_json::from_slice(&fs::read(fixture.root.join(STATE)).unwrap()).unwrap();
    assert_eq!(state["resources"]["base/a-job"]["definition_hash"], hash);
    let known = list(&["resource", "list", "--known"], "known");
    assert_eq!(
        known,
        json!({
            "resource_id": "base/a-job", "kind": "task", "definition_hash": hash,
            "effect_key": "list-test", "origin": "execution",
        }),
    );
}

#[test]
fn native_task_process_bounds_output_and_publishes_verified_known() {
    let fixture = Fixture::new();
    fixture.state(CURRENT_MANAGED_GENERATION);
    let observe: (&str, &[&str]) = (
        "printf '%s%s' observe- prefix; printf '%065536d' 0; test -f effect",
        &[
            "stdout", "observe-", "0", "prefix", "stdout", "", "65536", "", "exists", "effect",
        ],
    );
    let apply: (&str, &[&str]) = (
        "printf 'apply-prefix'; printf '%065536d' 0; printf 'clipped-stdout'; printf 'error-prefix' >&2; printf '%065536d' 0 >&2; printf 'clipped-stderr' >&2; printf done > effect",
        &[
            "stdout",
            "apply-prefix",
            "65536",
            "clipped-stdout",
            "stderr",
            "error-prefix",
            "65536",
            "clipped-stderr",
            "write",
            "effect",
            "done",
            "exit",
            "0",
        ],
    );
    profile(&fixture, json!({"job": task(&fixture, observe, apply)}));

    let before = fixture.snapshot();
    for (command, flags) in [
        ("validate", &["--allow-observe"][..]),
        ("plan", &["--show-task-output"]),
        ("status", &["--yes"]),
        ("diff", &["--config", CONFIG]),
    ] {
        run(&fixture, command, flags, 2);
    }
    run(&fixture, "validate", &[], 0);
    run(&fixture, "apply", &["--dry-run"], 2);
    assert_eq!(fixture.snapshot(), before);
    let denied_text = fixture.run(&["plan", "--config", CONFIG, "--format", "text"]);
    let denied = fixture.run(&["plan", "--config", CONFIG, "--format", "json"]);
    for output in [&denied_text, &denied] {
        assert_eq!(output.status.code(), Some(2), "{}", text(output));
        let stdout = std::str::from_utf8(&output.stdout).unwrap();
        let stderr = std::str::from_utf8(&output.stderr).unwrap();
        for notice in [
            "Loadout's observation writes are limited to saving an explicitly permanent approval in machine-local runtime configuration.",
            "Observe commands can have external effects, including file writes.",
            "The approval hash excludes current environment variable values and current external executable contents.",
        ] {
            assert_eq!(stderr.matches(notice).count(), 1, "{stderr}");
            assert!(!stdout.contains(notice), "{stdout}");
        }
        assert!(!stderr.contains("Allow observations?"), "{stderr}");
    }
    assert_contains(
        std::str::from_utf8(&denied_text.stdout).unwrap(),
        &["task observe base/job", "Unobserved", "blocked plan"],
    );
    assert_eq!(fixture.snapshot(), before);
    let denied_dry_run = run_output(&fixture, "apply", &["--dry-run"], 2);
    assert_eq!(denied_dry_run.stdout, denied_text.stdout);
    assert_eq!(denied_dry_run.stderr, denied_text.stderr);
    assert_eq!(fixture.snapshot(), before);
    let report: Value = serde_json::from_slice(&denied.stdout).unwrap();
    assert_eq!(report["format_version"], FORMAT_VERSION);
    assert_eq!(report["executable"], false);
    assert_eq!(
        report["diagnostics"],
        json!([{
            "kind": "task_blocked", "resource_id": "base/job", "reason": "unobserved",
        }])
    );
    assert_eq!(
        report["task_observations"],
        json!([{
            "resource_id": "base/job", "comparison": "desired_to_actual", "kind": "task",
            "result": {"status": "unobserved"}, "exit_code": null,
            "stdout_truncated": false, "stderr_truncated": false,
        }])
    );
    let truncated = run_output(&fixture, "plan", &["--allow-observe"], 0);
    let truncated_dry_run = run_output(&fixture, "apply", &["--dry-run", "--allow-observe"], 0);
    assert_eq!(truncated_dry_run.stdout, truncated.stdout);
    assert_eq!(truncated_dry_run.stderr, truncated.stderr);
    let truncated_text = String::from_utf8(truncated.stdout).unwrap();
    assert_contains(
        &truncated_text,
        &[
            "run_task base/job",
            "stdout truncated: true, stderr truncated: false",
        ],
    );
    assert!(!truncated_text.contains("observe-prefix"));
    let dry = run(
        &fixture,
        "apply",
        &[
            "--dry-run",
            "--yes",
            "--allow-observe",
            "--show-task-output",
        ],
        0,
    );
    assert_contains(
        &dry,
        &[
            "run_task",
            "stdout: observe-prefix",
            "stdout truncated: true, stderr truncated: false",
        ],
    );
    let warning = dry.find("Task output may contain secrets.").unwrap();
    let raw = dry.find("stdout: observe-prefix").unwrap();
    assert!(warning < raw);
    assert_eq!(
        dry[raw..].lines().next().unwrap().len(),
        "stdout: ".len() + 64 * 1024
    );
    assert!(!dry.contains("stdout: apply-prefix"));
    assert_eq!(fixture.snapshot(), before);

    let applied = run(
        &fixture,
        "apply",
        &["--yes", "--allow-observe", "--show-task-output"],
        0,
    );
    assert_contains(
        &applied,
        &[
            "stdout: observe-prefix",
            "stdout truncated: true, stderr truncated: true",
            "stdout: apply-prefix",
            "stderr: error-prefix",
        ],
    );
    for (label, marker) in [("stdout: ", "apply-prefix"), ("stderr: ", "error-prefix")] {
        let prefix = applied
            .lines()
            .find_map(|line| {
                line.strip_prefix(label)
                    .filter(|line| line.starts_with(marker))
            })
            .unwrap();
        assert_eq!(prefix.len(), 64 * 1024);
        assert!(prefix[marker.len()..].bytes().all(|byte| byte == b'0'));
    }
    assert!(
        applied.find("Task output may contain secrets.").unwrap()
            < applied.find("stdout: observe-prefix").unwrap()
    );
    assert_eq!(fs::read(fixture.root.join("home/effect")).unwrap(), b"done");
    let state = fs::read_to_string(fixture.root.join(STATE)).unwrap();
    let document: Value = serde_json::from_str(&state).unwrap();
    assert!(document["active_operation"].is_null());
    assert_eq!(
        document["resources"]["base/job"]["effect"]["origin"],
        "execution"
    );
    // The artifact records the command text, so search published state only for rendered output.
    assert!(!state.contains("0000000000000000000000000000000000000000000000000000000000000000"));
    assert!(!state.contains("observe-prefix"));
    assert!(!fixture.root.join("runtime-config").exists());

    let before = fixture.snapshot();
    let compact = run(&fixture, "plan", &["--allow-observe"], 0);
    assert_contains(
        &compact,
        &[
            "task observe base/job",
            "stdout truncated: true",
            "No changes. Already satisfied: 1",
        ],
    );
    assert!(!compact.contains("noop base/job"), "{compact}");
    let verbose = run(&fixture, "plan", &["--allow-observe", "--verbose"], 0);
    assert_contains(&verbose, &["noop base/job", "effective phase: none"]);
    assert!(!verbose.contains("Desired resource: base/job"), "{verbose}");
    let plan_text = fixture.run(&["plan", "--config", CONFIG, "--allow-observe"]);
    let explicit = fixture.run(&[
        "plan",
        "--config",
        CONFIG,
        "--allow-observe",
        "--format",
        "text",
    ]);
    assert_eq!(plan_text.stdout, explicit.stdout);
    assert_eq!(plan_text.stderr, explicit.stderr);
    let output = fixture.run(&[
        "plan",
        "--config",
        CONFIG,
        "--allow-observe",
        "--format",
        "json",
    ]);
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_contains(
        &stderr,
        &[
            "Task observations requesting permission",
            "Observe commands can have external effects",
        ],
    );
    assert_eq!(
        stderr
            .matches("Observe commands can have external effects")
            .count(),
        1
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["format_version"], FORMAT_VERSION);
    assert_eq!(report["executable"], true);
    assert_eq!(
        report["actions"],
        json!([{
            "resource_id": "base/job", "kind": "noop", "reason": "already_satisfied", "target_paths": [],
        }])
    );
    assert_eq!(
        report["task_observations"],
        json!([{
            "resource_id": "base/job", "comparison": "desired_to_actual", "kind": "task",
            "result": {"status": "satisfied"}, "exit_code": 0,
            "stdout_truncated": true, "stderr_truncated": false,
        }])
    );
    let diff = run(&fixture, "diff", &["--allow-observe", "--verbose"], 0);
    assert_contains(&diff, &["base/job", "satisfied"]);
    assert!(!diff.contains("stdout: observe-prefix"));
    assert_eq!(fixture.snapshot(), before);

    profile(
        &fixture,
        json!({"new": task(&fixture, ("exit 2", &["exit", "2"]), apply)}),
    );
    let before = fixture.snapshot();
    let output = fixture.run(&[
        "plan",
        "--config",
        CONFIG,
        "--allow-observe",
        "--format",
        "json",
    ]);
    assert_eq!(output.status.code(), Some(2), "{}", text(&output));
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        report["diagnostics"],
        json!([{
            "kind": "task_blocked", "resource_id": "base/new", "reason": "inspection_error", "inspection_error": "conflict",
        }])
    );
    assert_eq!(
        report["task_observations"],
        json!([
            {"resource_id": "base/job", "comparison": "known_to_actual", "kind": "task", "result": {"status": "satisfied"}, "exit_code": 0, "stdout_truncated": true, "stderr_truncated": false},
            {"resource_id": "base/new", "comparison": "desired_to_actual", "kind": "task", "result": {"status": "inspection_error", "reason": "conflict"}, "exit_code": 2, "stdout_truncated": false, "stderr_truncated": false},
        ])
    );
    assert_eq!(fixture.snapshot(), before);
}

#[test]
fn plan_and_dry_run_show_task_ordering_under_verbose_actions() {
    let fixture = Fixture::new();
    fixture.state(CURRENT_MANAGED_GENERATION);
    let unsatisfied: (&str, &[&str]) = ("exit 1", &["exit", "1"]);
    let satisfied: (&str, &[&str]) = ("exit 0", &["exit", "0"]);
    fs::write(
        fixture.root.join("portable/profiles/child.yaml"),
        serde_yaml::to_string(&json!({
            "schema_version": CURRENT_MANAGED_GENERATION,
            "id": "child",
            "resources": {"job": task(&fixture, unsatisfied, satisfied)}
        }))
        .unwrap(),
    )
    .unwrap();
    fs::write(
        fixture.root.join("portable/profiles/base.yaml"),
        serde_yaml::to_string(&json!({
            "schema_version": CURRENT_MANAGED_GENERATION,
            "id": "base",
            "stages": {"setup": {"after": []}},
            "includes": [{"id": "child", "stage": "setup"}],
            "resource_dependencies": [{"before": "other", "after": "child/job"}],
            "resources": {"other": task(&fixture, unsatisfied, satisfied)}
        }))
        .unwrap(),
    )
    .unwrap();

    let before = fixture.snapshot();
    for verbose in [false, true] {
        let mut flags = vec!["--allow-observe"];
        if verbose {
            flags.push("--verbose");
        }
        let plan = run_output(&fixture, "plan", &flags, 0);
        flags.push("--dry-run");
        let dry_run = run_output(&fixture, "apply", &flags, 0);
        assert_eq!(dry_run.stdout, plan.stdout);
        assert_eq!(dry_run.stderr, plan.stderr);
        let report = String::from_utf8(plan.stdout).unwrap();
        assert!(!report.contains("task observe"), "{report}");
        assert!(
            !report.contains("Desired resource: base/child/job"),
            "{report}"
        );
        let mut lines = report.lines();
        assert!(
            lines.any(|line| line == "run_task base/child/job: task unsatisfied"),
            "{report}"
        );
        if verbose {
            assert_contains(
                lines.next().unwrap(),
                &[
                    "  effective phase: stage/base/setup",
                    "source:",
                    "field=includes.stage",
                ],
            );
            assert_contains(
                lines.next().unwrap(),
                &[
                    "  direct dependency: base/other -> base/child/job",
                    "source:",
                ],
            );
        } else {
            assert!(!report.contains("effective phase:"), "{report}");
            assert!(!report.contains("direct dependency:"), "{report}");
        }
    }
    assert_eq!(fixture.snapshot(), before);
}

#[test]
fn missing_known_task_artifact_leaves_stdout_empty_and_preserves_observation_diagnostics() {
    let fixture = Fixture::new();
    fixture.state(CURRENT_MANAGED_GENERATION);
    profile(
        &fixture,
        json!({"old": task(
            &fixture,
            ("test -f effect", &["exists", "effect"]),
            ("printf done > effect", &["write", "effect", "done", "exit", "0"]),
        )}),
    );
    run(&fixture, "apply", &["--yes", "--allow-observe"], 0);
    let state: Value =
        serde_json::from_slice(&fs::read(fixture.root.join(STATE)).unwrap()).unwrap();
    let artifact = state["resources"]["base/old"]["effect"]["artifact"]["path"]
        .as_str()
        .unwrap();
    let manifest = format!("../state/loadout/{artifact}/manifest.json");
    let manifest_path = fixture.root.join("home").join(&manifest);
    let manifest_bytes = fs::read(&manifest_path).unwrap();
    let commands = [
        ("plan", &["--allow-observe", "--format", "text"][..]),
        ("plan", &["--allow-observe", "--format", "json"]),
        ("apply", &["--allow-observe", "--dry-run"]),
    ];
    let assert_failure = |command, flags| {
        let output = run_output(&fixture, command, flags, 1);
        assert!(output.stdout.is_empty(), "{}", text(&output));
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert_contains(&stderr, &["artifact"]);
        stderr
    };

    // The newer Desired observation completes before planning re-verifies the stale Known artifact.
    let remove = format!("printf observed > observed; /bin/rm -- '{manifest}' && exit 2");
    let marker = fixture.root.join("home/observed");
    profile(
        &fixture,
        json!({"new": task(
            &fixture,
            (&remove, &["write", "observed", "observed", "remove", &manifest, "exit", "2"]),
            ("exit 0", &["exit", "0"]),
        )}),
    );
    for (command, flags) in commands {
        let mut expected = fixture.snapshot();
        let stderr = assert_failure(command, flags);
        assert_contains(
            &stderr,
            &[
                "task observe base/new",
                "InspectionError(Conflict)",
                "exit: Some(2)",
            ],
        );
        assert!(!manifest_path.exists());
        assert_eq!(fs::read(&marker).unwrap(), b"observed");
        fs::remove_file(&marker).unwrap();
        expected.remove(
            Path::new("state/loadout")
                .join(artifact)
                .join("manifest.json")
                .as_path(),
        );
        assert_eq!(fixture.snapshot(), expected);
        fs::write(&manifest_path, &manifest_bytes).unwrap();
    }

    fs::remove_file(&manifest_path).unwrap();
    let before = fixture.snapshot();
    for (command, flags) in commands {
        let stderr = assert_failure(command, flags);
        assert!(!stderr.contains("task observe base/new"), "{stderr}");
        assert!(!marker.exists());
        assert_eq!(fixture.snapshot(), before);
    }
}

#[test]
fn native_task_timeout_retains_durable_operation_and_resolve_needs_confirmation() {
    let fixture = Fixture::new();
    fixture.state(CURRENT_MANAGED_GENERATION);
    let observe: (&str, &[&str]) = ("exit 1", &["exit", "1"]);
    let apply: (&str, &[&str]) = (
        "printf %s \"$$\" > pid; printf started > launched; printf '%s%s' timeout- prefix; sleep 5; printf late > late",
        &[
            "lock-and-write",
            "launched",
            "started",
            "stdout",
            "timeout-",
            "0",
            "prefix",
            "sleep",
            "5",
            "write",
            "late",
            "late",
        ],
    );
    let mut job = task(&fixture, observe, apply);
    job["properties"]["apply"]["timeout_seconds"] = json!(TIMEOUT_TEST_SECONDS);
    profile(&fixture, json!({"job": job}));

    let output = run(&fixture, "apply", &["--yes", "--allow-observe"], 1);
    assert_contains(&output, &["task execution base/job: timeout", "uncertain"]);
    assert!(!output.contains("stdout: timeout-prefix"));
    assert!(fixture.root.join("home/launched").is_file());
    assert!(!fixture.root.join("home/late").exists());
    #[cfg(unix)]
    {
        let pid: libc::pid_t = fs::read_to_string(fixture.root.join("home/pid"))
            .unwrap()
            .parse()
            .unwrap();
        assert!(pid > 0);
        // SAFETY: signal zero only probes the child PID recorded by the fixture.
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ESRCH)
        );
    }
    #[cfg(windows)]
    {
        let marker = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(fixture.root.join("home/launched"))
            .unwrap();
        marker
            .try_lock()
            .expect("the timed-out process should release its lock");
    }

    let state = fs::read_to_string(fixture.root.join(STATE)).unwrap();
    assert!(!state.contains("timeout-prefix"));
    let document: Value = serde_json::from_str(&state).unwrap();
    let operation = &document["active_operation"];
    let operation_id = operation["id"].as_str().unwrap();
    let action = &operation["actions"]["base/job"];
    assert_eq!(action["status"], "uncertain");
    assert_eq!(action["launch_attempted"], true);
    assert!(action["verified_outcome"].is_null());
    assert!(document["resources"].get("base/job").is_none());
    let before = fixture.snapshot();
    run(&fixture, "resolve", &[operation_id, "base/job", "--yes"], 2);
    run(&fixture, "resolve", &[operation_id, "base/job"], 0);
    run(
        &fixture,
        "resolve",
        &[operation_id, "base/job", "--as", "forget-known"],
        2,
    );
    assert_eq!(fixture.snapshot(), before);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};

        // A reader without delete sharing prevents replacement of the existing NTFS state file.
        let reader = fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .open(fixture.root.join(STATE))
            .unwrap();
        let failed = run(
            &fixture,
            "resolve",
            &[operation_id, "base/job", "--as", "forget-known", "--yes"],
            1,
        );
        assert_contains(&failed, &["cannot atomically replace state file"]);
        assert_eq!(fixture.snapshot(), before);
        drop(reader);
    }
    run(
        &fixture,
        "resolve",
        &[operation_id, "base/job", "--as", "forget-known", "--yes"],
        0,
    );
    let resolved: Value =
        serde_json::from_slice(&fs::read(fixture.root.join(STATE)).unwrap()).unwrap();
    assert!(resolved["active_operation"].is_null());
    assert_eq!(resolved["manual_resolutions"].as_array().unwrap().len(), 1);
    assert_eq!(
        fs::read(fixture.root.join("home/launched")).unwrap(),
        b"started"
    );
    assert!(!fixture.root.join("runtime-config").exists());
}

#[test]
fn recovery_requires_permission_and_precedes_fresh_plan_confirmation() {
    let fixture = Fixture::new();
    fixture.state(CURRENT_MANAGED_GENERATION);
    let observe: (&str, &[&str]) = ("exit 1", &["exit", "1"]);
    let apply: (&str, &[&str]) = ("exit 3", &["exit", "3"]);
    profile(&fixture, json!({"old": task(&fixture, observe, apply)}));
    run(&fixture, "apply", &["--yes", "--allow-observe"], 1);

    // Reconstruct the durable pending boundary from the validated recorded action.
    let state_path = fixture.root.join(STATE);
    let mut pending: Value = serde_json::from_slice(&fs::read(&state_path).unwrap()).unwrap();
    let operation = &mut pending["active_operation"];
    let old_operation = operation["id"].as_str().unwrap().to_owned();
    let old_action = &mut operation["actions"]["base/old"];
    let old_artifact =
        Path::new("state/loadout").join(old_action["artifact"]["path"].as_str().unwrap());
    old_action["status"] = json!("pending");
    old_action["launch_attempted"] = json!(false);
    fs::write(&state_path, serde_json::to_vec_pretty(&pending).unwrap()).unwrap();

    let new_observe: (&str, &[&str]) = (
        "printf observed > author-observed; exit 1",
        &["write", "author-observed", "observed", "exit", "1"],
    );
    let new_apply: (&str, &[&str]) = (
        "printf applied > new-effect",
        &["write", "new-effect", "applied", "exit", "0"],
    );
    profile(
        &fixture,
        json!({"new": task(&fixture, new_observe, new_apply)}),
    );
    let before = fixture.snapshot();
    let denied = run(&fixture, "apply", &["--yes"], 2);
    assert_contains(&denied, &["required task observations are unapproved"]);
    assert!(!denied.contains("prior operation recovery"));
    assert_eq!(fixture.snapshot(), before);

    let declined = run(&fixture, "apply", &["--allow-observe"], 2);
    let recovery = format!("prior operation recovery: {old_operation}");
    assert_contains(
        &declined,
        &[
            &recovery,
            "executable plan",
            "non-interactive apply requires --yes",
            "base/new",
        ],
    );
    assert!(declined.find(&recovery).unwrap() < declined.find("executable plan").unwrap());

    let after: Value = serde_json::from_slice(&fs::read(&state_path).unwrap()).unwrap();
    pending["active_operation"] = Value::Null;
    assert_eq!(after, pending);
    let mut after_tree = fixture.snapshot();
    // The old operation closed and its unreferenced artifact was collected.
    let mut allowed = before;
    allowed.retain(|path, _| !path.starts_with(&old_artifact));
    assert!(!fixture.root.join(&old_artifact).exists());
    for parent in old_artifact.ancestors().skip(1).take(3) {
        if !fixture.root.join(parent).exists() {
            allowed.remove(parent);
        }
    }
    assert_eq!(
        after_tree.remove(Path::new("home/author-observed")),
        Some(b"observed".to_vec())
    );
    allowed.remove(Path::new(STATE));
    after_tree.remove(Path::new(STATE));
    assert_eq!(after_tree, allowed);
}

#[cfg(unix)]
#[test]
fn interactive_observe_choices_write_only_the_explicit_runtime_grant() {
    const PROMPT: &str = "Allow observations?";
    const SCOPE: &str = "Observe commands can have external effects";
    const RAW_OUTPUT: &str = "raw-observe-output";
    let runtime_path = Path::new("runtime-config/loadout/loadout.yaml");
    let initial_runtime = b"schema_version: 1\nconfig_path: selected.yaml\n";
    let tasks = ["one", "two"];

    for inspection in ["plan", "status", "diff"] {
        let fixture = Fixture::new();
        fixture.state(CURRENT_MANAGED_GENERATION);
        let runtime = fixture.root.join(runtime_path);
        fs::create_dir_all(runtime.parent().unwrap()).unwrap();
        fs::write(&runtime, initial_runtime).unwrap();
        let resources: serde_json::Map<_, _> = tasks
            .iter()
            .map(|id| {
                let observe = format!(
                    "/bin/cat ../runtime-config/loadout/loadout.yaml >> runtime-at-launch-{id}; printf {RAW_OUTPUT}; test -f effect-{id}"
                );
                let apply = format!("printf done > effect-{id}");
                (id.to_string(), task(&fixture, (&observe, &[]), (&apply, &[])))
            })
            .collect();
        profile(&fixture, Value::Object(resources));

        if inspection == "diff" {
            run(&fixture, "apply", &["--yes", "--allow-observe"], 0);
            for id in tasks {
                fs::remove_file(fixture.root.join(format!("home/runtime-at-launch-{id}"))).unwrap();
            }
            fs::write(fixture.root.join("portable/config.yaml"), "invalid: true\n").unwrap();
        }

        let state_lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(fixture.root.join("state/loadout/state.lock"))
            .unwrap();
        state_lock.try_lock().unwrap();
        let before = fixture.snapshot();
        let denied_status = if inspection == "plan" { 2 } else { 1 };

        for format in ["text", "json"] {
            let mut args = vec![inspection, "--format", format];
            if inspection != "diff" {
                args.extend(["--config", CONFIG]);
            }
            for (reply, permitted, permanent) in [
                (Some(b"deny\n".as_slice()), false, false),
                (Some(b"once\n".as_slice()), true, false),
                (None, true, false),
                (Some(b"always\n".as_slice()), true, true),
            ] {
                let (output, stderr) = if let Some(reply) = reply {
                    let mut command = fixture.command();
                    command.args(&args);
                    let mut terminal = child::Terminal::start(command, &fixture.root, true, true);
                    terminal.wait_for_prompt(PROMPT);
                    assert_eq!(fs::read(&runtime).unwrap(), initial_runtime);
                    for id in tasks {
                        assert!(
                            !fixture
                                .root
                                .join(format!("home/runtime-at-launch-{id}"))
                                .exists()
                        );
                    }
                    terminal.answer(reply);
                    terminal.finish()
                } else {
                    let mut output = fixture.run(&[args.as_slice(), &["--allow-observe"]].concat());
                    let stderr = String::from_utf8(std::mem::take(&mut output.stderr)).unwrap();
                    (output, stderr)
                };
                let case = format!("{inspection} {format} {reply:?}");
                let expected_status = if permitted { 0 } else { denied_status };
                assert_eq!(
                    output.status.code(),
                    Some(expected_status),
                    "{case}: {stderr}"
                );
                assert_eq!(
                    stderr.matches(PROMPT).count(),
                    usize::from(reply.is_some()),
                    "{case}: {stderr}"
                );
                assert_eq!(stderr.matches(SCOPE).count(), 1, "{case}: {stderr}");
                assert_contains(
                    &stderr,
                    &[
                        "base/one",
                        "base/two",
                        "saved: no",
                        "machine-local runtime configuration",
                        "current environment variable values and current external executable contents",
                    ],
                );
                if reply.is_some() {
                    assert_contains(&stderr, &["Always saves approvals to"]);
                }

                let stdout = std::str::from_utf8(&output.stdout).unwrap();
                assert!(
                    !stdout.contains(PROMPT) && !stdout.contains(SCOPE),
                    "{case}: {stdout}"
                );
                assert!(!stdout.contains(RAW_OUTPUT), "{case}: {stdout}");
                if format == "json" {
                    assert!(stdout.ends_with('\n'), "{case}: {stdout}");
                    let report: Value = serde_json::from_str(stdout).unwrap();
                    assert_eq!(report["format_version"], FORMAT_VERSION, "{case}");
                    let observations: Vec<&Value> = if inspection == "plan" {
                        assert_eq!(report["executable"], permitted, "{case}");
                        report["task_observations"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .collect()
                    } else {
                        report["resources"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .flat_map(|row| row["observations"].as_array().unwrap())
                            .collect()
                    };
                    let (comparison, result, exit) = match (inspection, permitted) {
                        ("diff", true) => ("known_to_actual", "satisfied", json!(0)),
                        ("diff", false) => ("known_to_actual", "unobserved", Value::Null),
                        (_, true) => ("desired_to_actual", "unsatisfied", json!(1)),
                        (_, false) => ("desired_to_actual", "unobserved", Value::Null),
                    };
                    assert_eq!(observations.len(), tasks.len(), "{case}");
                    for (id, observation) in tasks.iter().zip(observations) {
                        assert_eq!(observation["resource_id"], format!("base/{id}"), "{case}");
                        assert_eq!(observation["comparison"], comparison, "{case}");
                        assert_eq!(observation["result"]["status"], result, "{case}");
                        assert_eq!(observation["exit_code"], exit, "{case}");
                    }
                } else if !permitted {
                    assert!(
                        stdout.to_lowercase().contains("unobserved"),
                        "{case}: {stdout}"
                    );
                }

                let mut after = fixture.snapshot();
                let runtime_at_exit = after.get(runtime_path).unwrap().clone();
                for id in tasks {
                    let marker = PathBuf::from(format!("home/runtime-at-launch-{id}"));
                    assert_eq!(
                        after.remove(&marker).as_ref(),
                        permitted.then_some(&runtime_at_exit),
                        "{case}: the observe must see the applicable runtime bytes at launch"
                    );
                    if permitted {
                        fs::remove_file(fixture.root.join(&marker)).unwrap();
                    }
                }
                if permanent {
                    let saved: Value = serde_yaml::from_slice(&runtime_at_exit).unwrap();
                    assert_eq!(saved["schema_version"], 2);
                    assert_eq!(saved["config_path"], "selected.yaml");
                    let grants = saved["task_observe_approvals"].as_array().unwrap();
                    assert_eq!(grants.len(), tasks.len());
                    for id in tasks {
                        assert!(
                            grants
                                .iter()
                                .any(|grant| grant["resource_id"] == format!("base/{id}"))
                        );
                    }
                    after.insert(runtime_path.to_path_buf(), initial_runtime.to_vec());
                }
                assert_eq!(after, before, "{case}");
            }
            let saved = fixture.snapshot();
            let using_saved = fixture.run(&args);
            assert_eq!(using_saved.status.code(), Some(0), "{}", text(&using_saved));
            let stderr = std::str::from_utf8(&using_saved.stderr).unwrap();
            assert_eq!(stderr.matches(SCOPE).count(), 1, "{stderr}");
            assert!(!stderr.contains(PROMPT), "{stderr}");
            if format == "json" {
                let report: Value = serde_json::from_slice(&using_saved.stdout).unwrap();
                assert_eq!(report["format_version"], FORMAT_VERSION);
            }
            for id in tasks {
                let marker = fixture.root.join(format!("home/runtime-at-launch-{id}"));
                assert_eq!(fs::read(&marker).unwrap(), saved[runtime_path]);
                fs::remove_file(marker).unwrap();
            }
            assert_eq!(fixture.snapshot(), saved);

            fs::write(
                &runtime,
                "schema_version: 2\nconfig_path: selected.yaml\ntask_observe_approvals: []\n",
            )
            .unwrap();
            let revoked = fixture.snapshot();
            let denied = fixture.run(&args);
            assert_eq!(
                denied.status.code(),
                Some(denied_status),
                "{}",
                text(&denied)
            );
            if format == "json" {
                let report: Value = serde_json::from_slice(&denied.stdout).unwrap();
                assert_eq!(report["format_version"], FORMAT_VERSION);
            }
            assert_eq!(fixture.snapshot(), revoked);
            fs::write(&runtime, initial_runtime).unwrap();
        }
        drop(state_lock);
    }
}

#[test]
fn native_observe_timeout_reports_partial_status_without_loadout_writes() {
    let fixture = Fixture::new();
    fixture.state(CURRENT_MANAGED_GENERATION);
    let slow: (&str, &[&str]) = (
        "printf started > observe-started; sleep 5",
        &["write", "observe-started", "started", "sleep", "5"],
    );
    let mut job = task(&fixture, slow, ("exit 0", &["exit", "0"]));
    job["properties"]["observe"]["timeout_seconds"] = json!(TIMEOUT_TEST_SECONDS);
    profile(
        &fixture,
        json!({"slow": job, "fast": task(&fixture, ("exit 1", &["exit", "1"]), ("exit 0", &["exit", "0"]))}),
    );
    let before = fixture.snapshot();
    let output = run_output(&fixture, "status", &["--allow-observe"], 1);
    let stderr = String::from_utf8(output.stderr).unwrap();
    let report = String::from_utf8(output.stdout).unwrap();
    assert_contains(
        &stderr,
        &[
            "machine-local runtime configuration",
            "Observe commands can have external effects",
            "current environment variable values and current external executable contents",
        ],
    );
    assert_contains(
        &report.to_lowercase(),
        &[
            "base/slow",
            "desired-to-actual",
            "timeout",
            "base/fast",
            "unsatisfied",
        ],
    );
    let mut after = fixture.snapshot();
    assert_eq!(
        after.remove(Path::new("home/observe-started")),
        Some(b"started".to_vec())
    );
    assert_eq!(after, before);
}

#[cfg(target_os = "linux")]
#[test]
fn blocked_post_observation_output_cannot_prevent_committing_a_verified_task() {
    use std::io::{ErrorKind, Read};
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    let fixture = Fixture::new();
    fixture.state(CURRENT_MANAGED_GENERATION);
    profile(
        &fixture,
        json!({"job": task(
            &fixture,
            ("test -f effect || exit 1; printf '%s%s' post- witness; printf '%065536d' 0; printf '%065536d' 0 >&2", &[]),
            ("printf x >> effect", &[]),
        )}),
    );

    let mut descriptors = [-1; 2];
    // SAFETY: pipe2 fills two independently owned descriptors on success.
    assert_eq!(
        unsafe { libc::pipe2(descriptors.as_mut_ptr(), libc::O_CLOEXEC) },
        0
    );
    // SAFETY: both descriptors came from the successful pipe2 call.
    let (mut reader, writer) = unsafe {
        (
            fs::File::from_raw_fd(descriptors[0]),
            fs::File::from_raw_fd(descriptors[1]),
        )
    };
    // SAFETY: both fcntl calls operate on the live pipe descriptor.
    unsafe {
        let capacity = libc::fcntl(reader.as_raw_fd(), libc::F_SETPIPE_SZ, 4096);
        assert!((4096..=65536).contains(&capacity));
        assert_eq!(
            libc::fcntl(reader.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK),
            0
        );
    }
    let mut child = fixture
        .command()
        .args([
            "apply",
            "--config",
            CONFIG,
            "--yes",
            "--allow-observe",
            "--show-task-output",
        ])
        .stdin(Stdio::null())
        .stdout(writer)
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let state_path = fixture.root.join(STATE);
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut bytes = Vec::new();
    let witness = b"stdout: post-witness";
    let saw_post_output = loop {
        let mut chunk = [0; 512];
        match reader.read(&mut chunk) {
            Ok(0) => break false,
            Ok(count) => bytes.extend_from_slice(&chunk[..count]),
            Err(error) if error.kind() == ErrorKind::WouldBlock => (),
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(_) => break false,
        }
        if bytes.windows(witness.len()).any(|part| part == witness) {
            break true;
        }
        if Instant::now() >= deadline {
            break false;
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    // The two retained 64 KiB prefixes cannot fit in the pipe once reading stops.
    let blocked = child.try_wait().unwrap().is_none();
    let state = fs::read(&state_path);
    let _ = child.kill();
    child.wait().unwrap();
    assert!(
        saw_post_output && blocked,
        "{}",
        String::from_utf8_lossy(&bytes)
    );

    let state: Value = serde_json::from_slice(&state.unwrap()).unwrap();
    assert_eq!(
        state["resources"]["base/job"]["effect"]["origin"],
        "execution"
    );
    if let Some(action) = state["active_operation"]["actions"].get("base/job") {
        assert_eq!(action["status"], "succeeded");
        assert_eq!(
            action["verified_outcome"]["post_observation"]["kind"],
            "satisfied"
        );
    } else {
        assert!(state["active_operation"].is_null());
    }
    run(&fixture, "apply", &["--yes", "--allow-observe"], 0);
    assert_eq!(fs::read(fixture.root.join("home/effect")).unwrap(), b"x");
}

#[test]
fn inspection_summarizes_only_healthy_task_rows() {
    let fixture = Fixture::new();
    fixture.state(CURRENT_MANAGED_GENERATION);
    let apply: (&str, &[&str]) = ("printf x > effect", &["write", "effect", "x", "exit", "0"]);
    let old = task(&fixture, ("test -f effect", &["exists", "effect"]), apply);
    profile(&fixture, json!({"job": old}));
    run(&fixture, "apply", &["--yes", "--allow-observe"], 0);
    let before = fixture.snapshot();

    for (command, healthy) in [
        ("status", "Healthy resources: 1."),
        ("diff", "Expected observations: 1."),
    ] {
        let compact = run_output(&fixture, command, &["--allow-observe"], 0);
        let explicit = run_output(
            &fixture,
            command,
            &["--allow-observe", "--format", "text"],
            0,
        );
        assert_eq!(compact.stdout, explicit.stdout);
        assert_eq!(compact.stderr, explicit.stderr);
        let stdout = String::from_utf8(compact.stdout).unwrap();
        assert_contains(&stdout, &[healthy]);
        assert!(!stdout.contains("base/job"), "{stdout}");
        let stderr = String::from_utf8(compact.stderr).unwrap();
        assert_eq!(
            stderr
                .matches("Observe commands can have external effects")
                .count(),
            1
        );
        let verbose = run_output(&fixture, command, &["--allow-observe", "--verbose"], 0);
        assert_contains(
            &String::from_utf8(verbose.stdout).unwrap(),
            &["base/job", "satisfied"],
        );
        let output = run_output(
            &fixture,
            command,
            &["--allow-observe", "--format", "json"],
            0,
        );
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["format_version"], FORMAT_VERSION);
        assert!(report["active_operation"].is_null());
        let resources = report["resources"].as_array().unwrap();
        assert_eq!(resources.len(), 1);
        assert_eq!(resources[0]["resource_id"], "base/job");
        let observations = resources[0]["observations"].as_array().unwrap();
        if command == "status" {
            assert_eq!(resources[0]["relationship"], "definitions_match");
            assert_eq!(resources[0]["desired"]["kind"], "task");
            assert_eq!(resources[0]["known"]["kind"], "task");
            assert_eq!(
                resources[0]["desired"]["definition_hash"],
                resources[0]["known"]["definition_hash"]
            );
            assert_eq!(observations.len(), 2);
            assert_eq!(observations[0]["comparison"], "desired_to_actual");
        } else {
            assert_eq!(resources[0]["kind"], "task");
            assert_eq!(observations.len(), 1);
        }
        assert_eq!(
            observations.last().unwrap()["comparison"],
            "known_to_actual"
        );
        assert!(
            observations
                .iter()
                .all(|observation| observation["result"]["status"] == "satisfied")
        );

        let denied = run_output(&fixture, command, &[], 1);
        assert_contains(
            &String::from_utf8(denied.stdout).unwrap(),
            &["base/job", "unobserved"],
        );
        let stderr = String::from_utf8(denied.stderr).unwrap();
        assert_eq!(
            stderr
                .matches("Observe commands can have external effects")
                .count(),
            1
        );
        assert!(!stderr.contains("Allow observations?"), "{stderr}");
    }
    assert_eq!(fixture.snapshot(), before);

    // The same definition under a different environment selection needs its own approval.
    let state: Value =
        serde_json::from_slice(&fs::read(fixture.root.join(STATE)).unwrap()).unwrap();
    let effect = &state["resources"]["base/job"]["effect"];
    let runtime = fixture.root.join("runtime-config/loadout/loadout.yaml");
    fs::create_dir_all(runtime.parent().unwrap()).unwrap();
    fs::write(
        runtime,
        serde_yaml::to_string(&json!({
            "schema_version": 2,
            "task_observe_approvals": [{
                "environment_config": effect["environment_config"],
                "resource_id": "base/job",
                "observe_hash": effect["observe_hash"],
            }],
        }))
        .unwrap(),
    )
    .unwrap();
    fs::copy(
        fixture.root.join("portable/config.yaml"),
        fixture.root.join("portable/alternate.yaml"),
    )
    .unwrap();
    for (config, approval, result, exit_code, relationship) in [
        (
            "../portable/alternate.yaml",
            &[][..],
            json!({"status": "unobserved"}),
            Value::Null,
            "definitions_match",
        ),
        (
            CONFIG,
            &["--allow-observe"][..],
            json!({"status": "inspection_error", "reason": "conflict"}),
            json!(2),
            "definition_changed",
        ),
    ] {
        if config == CONFIG {
            profile(
                &fixture,
                json!({"job": task(&fixture, ("exit 2", &["exit", "2"]), apply)}),
            );
        }
        let before = fixture.snapshot();
        let run_status = |format| {
            let args = [
                &["status", "--config", config, "--format", format][..],
                approval,
            ]
            .concat();
            let output = fixture.run(&args);
            assert_eq!(output.status.code(), Some(1), "{}", text(&output));
            output
        };
        let output = run_status("text");
        let stdout = String::from_utf8(output.stdout).unwrap().to_lowercase();
        assert_contains(
            &stdout,
            &[
                "base/job",
                "desired-to-actual",
                "known-to-actual",
                "satisfied",
                "healthy resources: 0.",
            ],
        );
        let expected = if exit_code.is_null() {
            "unobserved"
        } else {
            "conflict"
        };
        assert_contains(&stdout, &[expected]);
        assert!(
            !stdout.contains("no drift") && !stdout.contains("no differences"),
            "{stdout}"
        );
        let output = run_status("json");
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["format_version"], FORMAT_VERSION);
        assert_eq!(report["resources"][0]["relationship"], relationship);
        assert_eq!(
            report["resources"][0]["observations"],
            json!([
                {"resource_id": "base/job", "comparison": "desired_to_actual", "kind": "task", "result": result, "exit_code": exit_code, "stdout_truncated": false, "stderr_truncated": false},
                {"resource_id": "base/job", "comparison": "known_to_actual", "kind": "task", "result": {"status": "satisfied"}, "exit_code": 0, "stdout_truncated": false, "stderr_truncated": false},
            ])
        );
        assert_eq!(fixture.snapshot(), before);
    }
}

#[cfg(unix)]
#[test]
fn status_keeps_matching_task_when_only_desired_observation_conflicts() {
    let fixture = Fixture::new();
    fixture.state(CURRENT_MANAGED_GENERATION);
    fs::create_dir(fixture.root.join("scripts")).unwrap();
    fs::write(
        fixture.root.join("scripts/check.sh"),
        r#"case "$0" in
    */state/loadout/resources/base/job/*) ;;
    *) if test -f desired-conflict; then exit 2; fi ;;
esac
test -f effect
"#,
    )
    .unwrap();
    fs::write(
        fixture.root.join("portable/config.yaml"),
        "schema_version: 2\ndefault_profile: base\nprofile_discovery: {paths: [profiles]}\nstores: {scripts: {type: local, properties: {path: ../scripts}}}\n",
    )
    .unwrap();
    let mut job = task(&fixture, ("exit 1", &[]), ("printf x > effect", &[]));
    job["properties"]["observe"]["run"] = json!({
        "script": {
            "source": {"store": "scripts", "path": "check.sh"},
            "helpers": [],
            "interpreter": {"executable": "/bin/sh", "arguments": []},
            "arguments": [],
        },
    });
    profile(&fixture, json!({"job": job}));
    run(&fixture, "apply", &["--yes", "--allow-observe"], 0);

    // Both sides keep the same script bytes, but only Desired runs from the disposable bundle.
    fs::write(fixture.root.join("home/desired-conflict"), "").unwrap();
    let before = fixture.snapshot();
    let compact = run_output(&fixture, "status", &["--allow-observe"], 1);
    let stdout = String::from_utf8(compact.stdout).unwrap().to_lowercase();
    assert_contains(
        &stdout,
        &[
            "base/job: desired-to-known: definitions_match",
            "task desired-to-actual: unavailable: inspection_error: conflict",
            "task known-to-actual: observed: satisfied",
            "healthy resources: 0.",
        ],
    );
    let output = run_output(
        &fixture,
        "status",
        &["--allow-observe", "--format", "json"],
        1,
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["format_version"], FORMAT_VERSION);
    let rows = report["resources"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row["resource_id"], "base/job");
    assert_eq!(row["relationship"], "definitions_match");
    assert!(row["desired"]["definition_hash"].is_string());
    assert_eq!(
        row["desired"]["definition_hash"],
        row["known"]["definition_hash"]
    );
    assert_eq!(
        row["observations"],
        json!([
            {"resource_id": "base/job", "comparison": "desired_to_actual", "kind": "task", "result": {"status": "inspection_error", "reason": "conflict"}, "exit_code": 2, "stdout_truncated": false, "stderr_truncated": false},
            {"resource_id": "base/job", "comparison": "known_to_actual", "kind": "task", "result": {"status": "satisfied"}, "exit_code": 0, "stdout_truncated": false, "stderr_truncated": false},
        ])
    );
    assert_eq!(fixture.snapshot(), before);
}

#[cfg(windows)]
#[test]
fn powershell_script_task_runs_from_disposable_and_durable_bundles() {
    let fixture = Fixture::new();
    fixture.state(CURRENT_MANAGED_GENERATION);
    let store = fixture.root.join("scripts");
    fs::create_dir(&store).unwrap();
    fs::write(
        store.join("task.ps1"),
        r#"param([string] $Action)
$ErrorActionPreference = 'Stop'
$effect = [IO.Path]::Combine($PWD.Path, 'effect')
switch ($Action) {
    'observe' {
        [Console]::WriteLine('observe script started')
        if ([IO.File]::Exists("$effect.watch")) {
            [IO.File]::WriteAllText("$effect.observed", 'started')
        }
        if ([IO.File]::Exists($effect)) { exit 0 }
        exit 1
    }
    'apply' { [IO.File]::WriteAllText($effect, 'applied') }
    'remove' { [IO.File]::Delete($effect) }
}
exit 0
"#,
    )
    .unwrap();
    fs::write(
        fixture.root.join("portable/config.yaml"),
        "schema_version: 2\ndefault_profile: base\nprofile_discovery: {paths: [profiles]}\nstores: {scripts: {type: local, properties: {path: ../scripts}}}\n",
    )
    .unwrap();
    let powershell = PathBuf::from(std::env::var_os("SystemRoot").unwrap())
        .join("System32/WindowsPowerShell/v1.0/powershell.exe");
    let execution = |action| {
        json!({
            "working_directory": fixture.root.join("home"),
            "inherit_env": ["SystemRoot"],
            "timeout_seconds": TASK_TIMEOUT_SECONDS,
            "run": {"script": {
                "source": {"store": "scripts", "path": "task.ps1"},
                "helpers": [],
                "interpreter": {
                    "executable": powershell,
                    "arguments": ["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "RemoteSigned", "-File"],
                },
                "arguments": [action],
            }},
        })
    };
    profile(
        &fixture,
        json!({"job": {"type": "task", "properties": {
            "observe": execution("observe"),
            "apply": execution("apply"),
            "remove": execution("remove"),
        }}}),
    );

    let before = fixture.snapshot();
    let plan = run(
        &fixture,
        "apply",
        &["--dry-run", "--allow-observe", "--show-task-output"],
        0,
    );
    assert_contains(
        &plan,
        &[
            "observe script started",
            "Unsatisfied, exit: Some(1)",
            "run_task base/job",
        ],
    );
    assert_eq!(fixture.snapshot(), before);

    let effect = fixture.root.join("home/effect");
    run(&fixture, "apply", &["--yes", "--allow-observe"], 0);
    assert_eq!(fs::read_to_string(&effect).unwrap(), "applied");
    let state: Value =
        serde_json::from_slice(&fs::read(fixture.root.join(STATE)).unwrap()).unwrap();
    assert_eq!(state["resources"]["base/job"]["effect"]["kind"], "task");

    let before = fixture.snapshot();
    let plan = run(&fixture, "plan", &["--allow-observe"], 0);
    assert_contains(&plan, &["No changes."]);
    assert!(!plan.contains("task observe base/job"));
    assert!(!plan.contains("run_task base/job"));
    assert_eq!(fixture.snapshot(), before);

    let watch = effect.with_extension("watch");
    let observed = effect.with_extension("observed");
    fs::write(&watch, b"").unwrap();
    run(&fixture, "diff", &["--allow-observe"], 0);
    assert_eq!(fs::read_to_string(&observed).unwrap(), "started");
    fs::remove_file(&observed).unwrap();
    let before = fixture.snapshot();
    let junction = fixture.root.join("state-junction");
    let mut create_junction = Command::new(&powershell);
    create_junction
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "$ErrorActionPreference = 'Stop'; New-Item -ItemType Junction -Path $env:TEST_JUNCTION -Target $env:TEST_STATE | Out-Null",
        ])
        .env("TEST_JUNCTION", &junction)
        .env("TEST_STATE", fixture.root.join("state"));
    let output = child::run(create_junction, &fixture.root);
    assert!(output.status.success(), "{}", text(&output));

    // The bundle and its bytes are unchanged, but the alternate state path crosses a junction.
    let mut diff = fixture.command();
    diff.env("LOCALAPPDATA", &junction)
        .args(["diff", "--allow-observe", "--format", "json"]);
    let output = child::run(diff, &fixture.root);
    assert_eq!(output.status.code(), Some(1), "{}", text(&output));
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        report["resources"][0]["observations"],
        json!([{
            "resource_id": "base/job", "comparison": "known_to_actual", "kind": "task",
            "result": {"status": "inspection_error", "reason": "unavailable"}, "exit_code": null,
            "stdout_truncated": false, "stderr_truncated": false,
        }])
    );
    assert!(!observed.exists());
    fs::remove_dir(&junction).unwrap();
    assert_eq!(fixture.snapshot(), before);
    fs::remove_file(&watch).unwrap();

    profile(&fixture, json!({}));
    let removal = run(&fixture, "apply", &["--yes", "--allow-observe"], 0);
    assert_contains(
        &removal,
        &["remove_task base/job", "Unsatisfied, exit: Some(1)"],
    );
    assert!(!effect.exists());
    let state: Value =
        serde_json::from_slice(&fs::read(fixture.root.join(STATE)).unwrap()).unwrap();
    assert_eq!(state["resources"], json!({}));
    assert!(state["active_operation"].is_null());
}

#[test]
fn status_keeps_results_when_a_later_known_task_artifact_disappears() {
    let fixture = Fixture::new();
    fixture.state(CURRENT_MANAGED_GENERATION);
    let old = task(
        &fixture,
        ("test -f effect", &["exists", "effect"]),
        (
            "printf done > effect",
            &["write", "effect", "done", "exit", "0"],
        ),
    );
    profile(&fixture, json!({"old": old}));
    run(&fixture, "apply", &["--yes", "--allow-observe"], 0);
    let state: Value =
        serde_json::from_slice(&fs::read(fixture.root.join(STATE)).unwrap()).unwrap();
    let artifact = state["resources"]["base/old"]["effect"]["artifact"]["path"]
        .as_str()
        .unwrap();
    let manifest = format!("../state/loadout/{artifact}/manifest.json");
    let manifest_path = fixture.root.join("home").join(&manifest);
    let script = format!("printf observed > observed; /bin/rm -- '{manifest}' && exit 1");
    let new = task(
        &fixture,
        (
            &script,
            &[
                "write", "observed", "observed", "remove", &manifest, "exit", "1",
            ],
        ),
        ("exit 0", &["exit", "0"]),
    );
    profile(&fixture, json!({"new": new}));
    let mut expected = fixture.snapshot();

    let partial = run_output(
        &fixture,
        "status",
        &["--allow-observe", "--format", "json"],
        1,
    );
    let report: Value = serde_json::from_slice(&partial.stdout).unwrap();
    assert_eq!(report["format_version"], FORMAT_VERSION);
    assert_eq!(report["diagnostics"], json!([]));
    let rows = report["resources"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["resource_id"], "base/new");
    assert_eq!(rows[0]["relationship"], "desired_only");
    assert_eq!(
        rows[0]["observations"][0]["result"]["status"],
        "unsatisfied"
    );
    assert_eq!(rows[1]["resource_id"], "base/old");
    assert_eq!(rows[1]["relationship"], "known_only");
    assert_eq!(
        rows[1]["observations"],
        json!([{
            "resource_id": "base/old", "comparison": "known_to_actual", "kind": "task",
            "result": {"status": "inspection_error", "reason": "unavailable"}, "exit_code": null,
            "stdout_truncated": false, "stderr_truncated": false,
        }])
    );
    assert!(!manifest_path.exists());
    let marker = fixture.root.join("home/observed");
    assert_eq!(fs::read(&marker).unwrap(), b"observed");
    fs::remove_file(&marker).unwrap();
    expected
        .remove(
            &Path::new("state/loadout")
                .join(artifact)
                .join("manifest.json"),
        )
        .unwrap();
    assert_eq!(fixture.snapshot(), expected);

    for command in ["status", "diff"] {
        for format in ["text", "json"] {
            let failed = run_output(
                &fixture,
                command,
                &["--allow-observe", "--format", format],
                1,
            );
            assert!(failed.stdout.is_empty(), "{}", text(&failed));
            assert!(!failed.stderr.is_empty(), "{}", text(&failed));
            assert_eq!(fixture.snapshot(), expected);
        }
    }
}

#[cfg(unix)]
#[test]
fn diff_keeps_results_and_unfinished_operation_when_a_known_task_artifact_disappears() {
    let fixture = Fixture::new();
    fixture.state(CURRENT_MANAGED_GENERATION);
    let old = task(
        &fixture,
        ("test -f old-effect", &["exists", "old-effect"]),
        (
            "printf done > old-effect",
            &["write", "old-effect", "done", "exit", "0"],
        ),
    );
    profile(&fixture, json!({"old": old}));
    run(&fixture, "apply", &["--yes", "--allow-observe"], 0);

    let state_path = fixture.root.join(STATE);
    let state: Value = serde_json::from_slice(&fs::read(&state_path).unwrap()).unwrap();
    let artifact = state["resources"]["base/old"]["effect"]["artifact"]["path"]
        .as_str()
        .unwrap();
    let manifest = Path::new("state/loadout")
        .join(artifact)
        .join("manifest.json");
    let script = format!(
        "if test -f trigger; then /bin/rm -- '../{}' || exit 2; fi; test -f first-effect",
        manifest.display()
    );
    let first = task(
        &fixture,
        (&script, &[]),
        ("printf done > first-effect", &[]),
    );
    let drift = task(
        &fixture,
        ("test -f drift-effect", &[]),
        ("printf done > drift-effect", &[]),
    );
    profile(
        &fixture,
        json!({"first": first, "old": old, "drift": drift}),
    );
    run(&fixture, "apply", &["--yes", "--allow-observe"], 0);
    fs::remove_file(fixture.root.join("home/drift-effect")).unwrap();

    let mut state: Value = serde_json::from_slice(&fs::read(&state_path).unwrap()).unwrap();
    state["active_operation"] = running_release_operation(&state["resources"]["base/old"]);
    fs::write(&state_path, serde_json::to_vec(&state).unwrap()).unwrap();
    fs::write(fixture.root.join("home/trigger"), []).unwrap();
    let manifest_path = fixture.root.join(&manifest);
    let manifest_bytes = fs::read(&manifest_path).unwrap();
    fs::write(fixture.root.join("portable/config.yaml"), "invalid: true\n").unwrap();
    let before = fixture.snapshot();
    let unavailable = run_output(
        &fixture,
        "status",
        &["--allow-observe", "--format", "json"],
        2,
    );
    let report: Value = serde_json::from_slice(&unavailable.stdout).unwrap();
    assert_eq!(report["format_version"], FORMAT_VERSION);
    assert!(report["profile_id"].is_null());
    assert_eq!(report["resources"], json!([]));
    assert_eq!(report["diagnostics"][0]["kind"], "desired_unavailable");
    assert_eq!(report["diagnostics"][0]["reason"], "configuration_invalid");
    assert_eq!(
        report["active_operation"]["operation_id"],
        "interrupted-release"
    );
    assert_eq!(fixture.snapshot(), before);
    let mut expected = fixture.snapshot();
    expected.remove(&manifest).unwrap();

    let compact = run_output(&fixture, "diff", &["--allow-observe"], 1);
    let compact = String::from_utf8(compact.stdout).unwrap().to_lowercase();
    assert_contains(
        &compact,
        &[
            "expected observations: 1.",
            "base/drift",
            "unsatisfied",
            "base/old",
            "unavailable",
            "interrupted-release",
            "running",
        ],
    );
    assert!(!compact.contains("base/first"), "{compact}");
    assert!(
        !compact.contains("no drift") && !compact.contains("no differences"),
        "{compact}"
    );
    assert_eq!(fixture.snapshot(), expected);
    fs::write(&manifest_path, manifest_bytes).unwrap();

    let partial = run_output(
        &fixture,
        "diff",
        &["--allow-observe", "--format", "json"],
        1,
    );
    let report: Value = serde_json::from_slice(&partial.stdout).unwrap();
    assert_eq!(report["format_version"], FORMAT_VERSION);
    assert_eq!(
        report["active_operation"],
        json!({"operation_id": "interrupted-release", "actions": [{
            "action_id": "base/old", "resource_id": "base/old", "kind": "release_task", "status": "running",
        }]})
    );
    let rows = report["resources"].as_array().unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0]["resource_id"], "base/drift");
    assert_eq!(
        rows[0]["observations"][0]["result"]["status"],
        "unsatisfied"
    );
    assert_eq!(rows[1]["resource_id"], "base/first");
    assert_eq!(rows[1]["observations"][0]["result"]["status"], "satisfied");
    assert_eq!(rows[2]["kind"], "task");
    assert_eq!(
        rows[2]["observations"],
        json!([{
            "resource_id": "base/old", "comparison": "known_to_actual", "kind": "task",
            "result": {"status": "inspection_error", "reason": "unavailable"}, "exit_code": null,
            "stdout_truncated": false, "stderr_truncated": false,
        }])
    );
    assert_eq!(fixture.snapshot(), expected);
}

#[test]
fn status_attributes_truncation_to_the_matching_observation_source() {
    let fixture = Fixture::new();
    fixture.state(CURRENT_MANAGED_GENERATION);
    let apply: (&str, &[&str]) = ("printf x > effect", &["write", "effect", "x", "exit", "0"]);
    let old: (&str, &[&str]) = (
        "printf '%065537d' 0 >&2; test -f effect",
        &["stderr", "", "65537", "", "exists", "effect"],
    );
    profile(&fixture, json!({"job": task(&fixture, old, apply)}));
    run(&fixture, "apply", &["--yes", "--allow-observe"], 0);

    let new: (&str, &[&str]) = (
        "printf '%065537d' 0; test -f effect",
        &["stdout", "", "65537", "", "exists", "effect"],
    );
    profile(&fixture, json!({"job": task(&fixture, new, apply)}));
    let before = fixture.snapshot();
    let status = run_output(
        &fixture,
        "status",
        &["--allow-observe", "--format", "json"],
        0,
    );
    let report: Value = serde_json::from_slice(&status.stdout).unwrap();
    let row = &report["resources"][0];
    assert_eq!(row["relationship"], "definition_changed");
    assert_eq!(
        row["observations"],
        json!([
            {"resource_id": "base/job", "comparison": "desired_to_actual", "kind": "task", "result": {"status": "satisfied"}, "exit_code": 0, "stdout_truncated": true, "stderr_truncated": false},
            {"resource_id": "base/job", "comparison": "known_to_actual", "kind": "task", "result": {"status": "satisfied"}, "exit_code": 0, "stdout_truncated": false, "stderr_truncated": true},
        ])
    );
    assert_contains(
        &run(&fixture, "status", &["--allow-observe"], 0),
        &["base/job: desired-to-known: definition_changed"],
    );
    assert_eq!(fixture.snapshot(), before);
}

fn running_release_operation(old: &Value) -> Value {
    current_operation(json!({
        "id": "interrupted-release",
        "desired_hash": format!("sha256:{}", "0".repeat(64)),
        "actions": {"base/old": {
            "kind": "release_task", "resource_id": "base/old",
            "environment_config": old["effect"]["environment_config"],
            "definition_hash": old["definition_hash"], "old_definition_hash": old["definition_hash"],
            "old_effect": old["effect"], "artifact": old["effect"]["artifact"],
            "precondition": {"kind": "task_observation", "source": "old", "result": "satisfied"},
            "postcondition": {"kind": "known_absent"},
            "launch_attempted": false, "verified_outcome": null, "status": "running"
        }},
        "schedule": ["base/old"], "skip_reasons": {},
        "graph": {
            "actions": [{"id":"base/old", "resource_id":"base/old", "role":"stale_remove",
                "topology_authority":{"current":[],"historical":[]}, "topology_delta":empty_task_topology_delta()}],
            "direct_edges": [], "barriers": [], "schedule": ["base/old"],
            "stale_topology_snapshot": {"current":[],"historical":[]}
        }
    }))
}

#[test]
fn running_release_requires_its_own_old_observe_approval_before_recovery() {
    let fixture = Fixture::new();
    fixture.state(CURRENT_MANAGED_GENERATION);
    let old = task(
        &fixture,
        (
            "printf x >> old-observed; test -f old-effect",
            &["append", "old-observed", "x", "exists", "old-effect"],
        ),
        (
            "printf x >> old-effect",
            &["append", "old-effect", "x", "exit", "0"],
        ),
    );
    let new = task(
        &fixture,
        (
            "printf x >> new-observed; test -f new-effect",
            &["append", "new-observed", "x", "exists", "new-effect"],
        ),
        (
            "printf x >> new-effect",
            &["append", "new-effect", "x", "exit", "0"],
        ),
    );
    profile(&fixture, json!({"old": old, "new": new}));
    run(&fixture, "apply", &["--yes", "--allow-observe"], 0);
    profile(&fixture, json!({"new": new}));
    let state_path = fixture.root.join(STATE);
    let mut document: Value = serde_json::from_slice(&fs::read(&state_path).unwrap()).unwrap();
    let old = &document["resources"]["base/old"];
    let new = &document["resources"]["base/new"];
    let runtime = fixture.root.join("runtime-config/loadout/loadout.yaml");
    fs::create_dir_all(runtime.parent().unwrap()).unwrap();
    let approvals = json!({"schema_version": 2, "task_observe_approvals": [{
        "environment_config": new["effect"]["environment_config"],
        "resource_id": "base/new",
        "observe_hash": new["effect"]["observe_hash"]
    }]});
    fs::write(&runtime, serde_yaml::to_string(&approvals).unwrap()).unwrap();

    // Model an interruption after marking a recorded persistent release running.
    document["active_operation"] = running_release_operation(old);
    fs::write(&state_path, serde_json::to_vec(&document).unwrap()).unwrap();

    let old_observed = fixture.root.join("home/old-observed");
    let initial_old_observes = fs::read(&old_observed).unwrap();
    let before = fixture.snapshot();
    let denied = run(&fixture, "apply", &["--yes"], 2);
    assert_contains(&denied, &["required task observations are unapproved"]);
    assert!(!denied.contains("prior operation recovery"));
    assert_eq!(fixture.snapshot(), before);

    let recovered = run(&fixture, "apply", &["--yes", "--allow-observe"], 0);
    assert_contains(
        &recovered,
        &["prior operation recovery: interrupted-release"],
    );
    for (id, saved) in [("base/new", "saved: yes"), ("base/old", "saved: no")] {
        assert!(
            recovered
                .lines()
                .any(|line| line.trim_start().starts_with(id) && line.contains(saved)),
            "{recovered}"
        );
    }
    let mut expected = initial_old_observes;
    expected.push(b'x');
    assert_eq!(fs::read(old_observed).unwrap(), expected);
    let after: Value = serde_json::from_slice(&fs::read(state_path).unwrap()).unwrap();
    assert!(after["active_operation"].is_null());
    assert!(after["resources"].get("base/old").is_none());
    assert_eq!(
        after["resources"]["base/new"],
        document["resources"]["base/new"]
    );
    assert_eq!(
        fs::read(fixture.root.join("home/old-effect")).unwrap(),
        b"x"
    );
    assert_eq!(
        fs::read(fixture.root.join("home/new-effect")).unwrap(),
        b"x"
    );
    assert_eq!(
        fs::read(runtime).unwrap(),
        before[Path::new("runtime-config/loadout/loadout.yaml")]
    );
}

#[cfg(unix)]
#[test]
fn earlier_task_cannot_redirect_a_later_tasks_preflight_executable() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let fixture = Fixture::new();
    fixture.state(CURRENT_MANAGED_GENERATION);
    let home = fixture.root.join("home");
    for (name, contents) in [
        ("original", "#!/bin/sh\nprintf original > second-effect\n"),
        (
            "replacement",
            "#!/bin/sh\nprintf replacement > second-effect\n",
        ),
    ] {
        let path = home.join(name);
        fs::write(&path, contents).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let executable = home.join("selected");
    symlink("original", &executable).unwrap();
    let first = task(
        &fixture,
        ("test -f first-effect", &[]),
        (
            "/bin/ln -sfn replacement selected && printf first > first-effect",
            &[],
        ),
    );
    let mut second = task(&fixture, ("test -f second-effect", &[]), ("exit 1", &[]));
    second["depends_on"] = json!(["first"]);
    second["properties"]["apply"]["run"]["process"] =
        json!({"executable": executable, "arguments": []});
    profile(&fixture, json!({"first": first, "second": second}));

    let report = run(&fixture, "apply", &["--yes", "--allow-observe"], 1);
    assert_contains(&report, &["apply failed after committing: base/first"]);
    assert_eq!(fs::read(home.join("first-effect")).unwrap(), b"first");
    assert_eq!(fs::read_link(executable).unwrap(), Path::new("replacement"));
    assert!(!home.join("second-effect").exists());
    let state: Value =
        serde_json::from_slice(&fs::read(fixture.root.join(STATE)).unwrap()).unwrap();
    assert!(state["active_operation"].is_null());
    assert_eq!(
        state["resources"]["base/first"]["effect"]["origin"],
        "execution"
    );
    assert!(state["resources"].get("base/second").is_none());
}

#[test]
fn durable_removal_recovers_without_approval_for_the_known_it_eliminates() {
    let fixture = Fixture::new();
    fixture.state(CURRENT_MANAGED_GENERATION);
    let observe: (&str, &[&str]) = (
        "printf x >> observed; test -f effect",
        &["append", "observed", "x", "exists", "effect"],
    );
    let apply: (&str, &[&str]) = ("printf x > effect", &["write", "effect", "x", "exit", "0"]);
    let remove: (&str, &[&str]) = (
        "printf x >> removed; /bin/rm -f effect",
        &["append", "removed", "x", "remove", "effect", "exit", "0"],
    );
    let mut job = task(&fixture, observe, apply);
    let removal = task(&fixture, observe, remove)["properties"]["apply"].clone();
    let properties = job["properties"].as_object_mut().unwrap();
    properties.remove("persistent");
    properties.insert("remove".into(), removal);
    profile(&fixture, json!({"job": job}));
    run(&fixture, "apply", &["--yes", "--allow-observe"], 0);

    let state_path = fixture.root.join(STATE);
    let mut state: Value = serde_json::from_slice(&fs::read(&state_path).unwrap()).unwrap();
    let old = &state["resources"]["base/job"];
    let artifact =
        Path::new("state/loadout").join(old["effect"]["artifact"]["path"].as_str().unwrap());
    let manifest: Value = serde_json::from_slice(
        &fs::read(fixture.root.join(&artifact).join("manifest.json")).unwrap(),
    )
    .unwrap();
    let delta = empty_task_topology_delta();
    // Model the interruption between durable remove verification and its Known commit.
    state["active_operation"] = current_operation(json!({
        "id": "verified-removal",
        "desired_hash": format!("sha256:{}", "0".repeat(64)),
        "actions": {"base/job": {
            "kind": "remove_task", "resource_id": "base/job",
            "environment_config": old["effect"]["environment_config"],
            "definition_hash": old["definition_hash"], "old_definition_hash": old["definition_hash"],
            "old_effect": old["effect"], "artifact": old["effect"]["artifact"],
            "execution": manifest["removal"]["execution"],
            "precondition": {"kind": "task_observation", "source": "old", "result": "satisfied"},
            "postcondition": {"kind": "task_observation", "source": "old", "result": "unsatisfied"},
            "launch_attempted": true, "status": "running",
            "verified_outcome": {"exit_code": 0, "post_observation": {"kind": "unsatisfied"}, "managed_data": {}}
        }},
        "schedule": ["base/job"], "skip_reasons": {},
        "graph": {
            "actions": [{"id":"base/job", "resource_id":"base/job", "role":"stale_remove",
                "topology_authority":{"current":[],"historical":[]}, "topology_delta":delta}],
            "direct_edges": [], "barriers": [], "schedule": ["base/job"],
            "stale_topology_snapshot": {"current":[],"historical":[]}
        }
    }));
    fs::write(&state_path, serde_json::to_vec(&state).unwrap()).unwrap();
    let home = fixture.root.join("home");
    fs::remove_file(home.join("effect")).unwrap();
    fs::write(home.join("removed"), b"x").unwrap();
    profile(&fixture, json!({}));
    let before = fixture.snapshot();
    assert_contains(&run(&fixture, "diff", &[], 1), &["unobserved"]);
    assert_eq!(fixture.snapshot(), before);

    let report = run(&fixture, "apply", &["--yes"], 0);
    assert_contains(
        &report,
        &[
            "prior operation recovery: verified-removal",
            "0 committed actions",
        ],
    );
    let after: Value = serde_json::from_slice(&fs::read(state_path).unwrap()).unwrap();
    state["active_operation"] = Value::Null;
    state["resources"] = json!({});
    assert_eq!(after, state);
    assert!(!fixture.root.join(&artifact).exists());

    let mut expected = before;
    expected.retain(|path, _| !path.starts_with(&artifact));
    for parent in artifact.ancestors().skip(1).take(3) {
        if !fixture.root.join(parent).exists() {
            expected.remove(parent);
        }
    }
    expected.remove(Path::new(STATE));
    let mut actual = fixture.snapshot();
    actual.remove(Path::new(STATE));
    assert_eq!(actual, expected);
}

#[cfg(windows)]
#[test]
fn windows_batch_files_cannot_be_launched_directly_by_any_task_role() {
    for (extension, role) in [("BAT", "observe"), ("CmD", "apply"), ("bat", "remove")] {
        let fixture = Fixture::new();
        fixture.state(CURRENT_MANAGED_GENERATION);
        let marker = fixture.root.join("home/batch-launched");
        let batch = fixture.root.join(format!("child.{extension}"));
        fs::write(
            &batch,
            b"@echo off\r\necho launched>batch-launched\r\nexit /b 0\r\n",
        )
        .unwrap();
        let mut job = task(
            &fixture,
            ("", &["exists", "effect"]),
            ("", &["write", "effect", "x", "exit", "0"]),
        );
        let mut execution = job["properties"]["apply"].clone();
        execution["run"]["process"] = json!({"executable": batch, "arguments": []});
        if role == "remove" {
            job["properties"]
                .as_object_mut()
                .unwrap()
                .remove("persistent");
        }
        job["properties"][role] = execution;
        profile(&fixture, json!({"job": job}));
        if role == "remove" {
            run(&fixture, "apply", &["--yes", "--allow-observe"], 0);
            profile(&fixture, json!({}));
        }
        let mut expected = fixture.snapshot();
        let (command, flags, code) = if role == "observe" {
            ("status", &["--allow-observe"][..], 1)
        } else {
            ("apply", &["--yes", "--allow-observe"][..], 2)
        };
        let report = run(&fixture, command, flags, code);
        let diagnostic = if role == "observe" {
            "task desired-to-actual: unavailable: inspection_error: Unavailable"
        } else {
            "task runner preflight failed"
        };
        assert_contains(&report, &[diagnostic]);
        assert!(!marker.exists());
        if role == "apply" {
            expected.insert(PathBuf::from("state/loadout/state.lock"), Vec::new());
        }
        assert_eq!(fixture.snapshot(), expected, "{role}");
    }
}

#[test]
fn approval_before_recovery_covers_the_known_produced_by_a_durable_run() {
    for repeated in [false, true] {
        let fixture = Fixture::new();
        fixture.state(CURRENT_MANAGED_GENERATION);
        let observe: (&str, &[&str]) = (
            "printf x >> observed; test -f effect",
            &["append", "observed", "x", "exists", "effect"],
        );
        let apply: (&str, &[&str]) = (
            "printf x >> effect",
            &["append", "effect", "x", "exit", "0"],
        );
        profile(&fixture, json!({"job": task(&fixture, observe, apply)}));
        run(&fixture, "apply", &["--yes", "--allow-observe"], 0);
        profile(&fixture, json!({}));

        let state_path = fixture.root.join(STATE);
        let mut document: Value = serde_json::from_slice(&fs::read(&state_path).unwrap()).unwrap();
        let known = document["resources"]["base/job"].clone();
        let artifact = &known["effect"]["artifact"];
        let manifest: Value = serde_json::from_slice(
            &fs::read(
                fixture
                    .root
                    .join("state/loadout")
                    .join(artifact["path"].as_str().unwrap())
                    .join("manifest.json"),
            )
            .unwrap(),
        )
        .unwrap();
        let mut final_effect = known["effect"].clone();
        let template = final_effect.as_object_mut().unwrap();
        for field in ["managed_data", "origin"] {
            template.remove(field);
        }
        let mut action = json!({
            "kind": "run_task", "resource_id": "base/job",
            "environment_config": final_effect["environment_config"],
            "definition_hash": known["definition_hash"],
            "final_effect": final_effect, "artifact": artifact,
            "execution": manifest["apply"]["execution"],
            "precondition":{"kind":"task_observation","source":"desired","result":"unsatisfied"},
            "postcondition":{"kind":"task_observation","source":"desired","result":"satisfied"},
            "launch_attempted":true,"status":"running",
            "verified_outcome":{"exit_code":0,"post_observation":{"kind":"satisfied"},"managed_data":{}}
        });
        if repeated {
            // Give the superseded Known its own approval identity.
            let mut previous = known.clone();
            previous["effect"]["environment_config"] = json!(fixture.root.join("previous.yaml"));
            action["old_definition_hash"] = known["definition_hash"].clone();
            action["old_effect"] = previous["effect"].clone();
            document["resources"]["base/job"] = previous;
        } else {
            document["resources"] = json!({});
        }
        // Restore the durable boundary before the run's Known update was published.
        document["active_operation"] = current_operation(json!({
            "id":"verified-run","desired_hash":format!("sha256:{}", "0".repeat(64)),
            "actions":{"base/job": action},
            "schedule":["base/job"],"skip_reasons":{},
            "graph":{
                "actions":[{"id":"base/job","resource_id":"base/job",
                    "role": if repeated {"current_change"} else {"current_create"},
                    "topology_authority":{"current":[],"historical":[]},
                    "topology_delta":empty_task_topology_delta()}],
                "direct_edges":[],"barriers":[],"schedule":["base/job"],
                "stale_topology_snapshot":{"current":[],"historical":[]}
            }
        }));
        fs::write(&state_path, serde_json::to_vec(&document).unwrap()).unwrap();

        let home = fixture.root.join("home");
        let observed_before = fs::read(home.join("observed")).unwrap();
        let before = fixture.snapshot();
        let denied = run(&fixture, "apply", &["--yes"], 2);
        assert_contains(&denied, &["required task observations are unapproved"]);
        assert_eq!(fixture.snapshot(), before);

        let report = run(&fixture, "apply", &["--yes", "--allow-observe"], 0);
        assert_contains(
            &report,
            &[
                "prior operation recovery: verified-run",
                "release_task",
                "1 committed actions",
            ],
        );
        let approval = report
            .lines()
            .find(|line| line.trim_start().starts_with("base/job |"))
            .unwrap();
        assert_contains(
            approval,
            &[known["effect"]["observe_hash"].as_str().unwrap()],
        );
        assert_eq!(
            report
                .lines()
                .filter(|line| line.trim_start().starts_with("base/job |"))
                .count(),
            1
        );
        assert!(fs::read(home.join("observed")).unwrap().len() > observed_before.len());
        assert_eq!(fs::read(home.join("effect")).unwrap(), b"x");
        assert!(!fixture.root.join("runtime-config").exists());
        let after: Value = serde_json::from_slice(&fs::read(&state_path).unwrap()).unwrap();
        assert!(after["active_operation"].is_null());
        assert_eq!(after["resources"], json!({}));
    }
}

#[cfg(unix)]
#[test]
fn mixed_apply_rechecks_satisfied_directory_link_sources_after_task_observations() {
    let fixture = Fixture::new();
    fixture.state(CURRENT_MANAGED_GENERATION);
    let source = fixture.root.join("store/source");
    fs::create_dir_all(&source).unwrap();
    fs::write(
        fixture.root.join("portable/config.yaml"),
        "schema_version: 2\ndefault_profile: base\nprofile_discovery: { paths: [profiles] }\nstores:\n  files: { type: local, properties: { path: ../store } }\n",
    )
    .unwrap();
    let link = json!({
        "type": "file",
        "properties": {
            "kind": "directory", "operation": "link",
            "source": {"store": "files", "path": "source"}, "target": "~/linked"
        }
    });
    profile(&fixture, json!({"link": link}));
    run(&fixture, "apply", &["--yes"], 0);
    let target = fixture.root.join("home/linked");
    let expected_link = fs::read_link(&target).unwrap();
    let state_path = fixture.root.join(STATE);
    let before = fs::read(&state_path).unwrap();

    let job = task(
        &fixture,
        (
            "if test -f observed-twice; then /bin/rmdir ../store/source || exit 2; elif test -f observed-once; then : > observed-twice; else : > observed-once; fi; exit 1",
            &[],
        ),
        ("printf launched > launched", &[]),
    );
    profile(&fixture, json!({"link": link, "job": job}));
    let report = run(&fixture, "apply", &["--yes", "--allow-observe"], 2);
    assert_contains(&report, &["Preflight"]);
    assert!(!source.exists());
    assert!(!fixture.root.join("home/launched").exists());
    assert!(!fixture.root.join("state/loadout/resources").exists());
    assert_eq!(fs::read_link(target).unwrap(), expected_link);
    assert_eq!(fs::read(state_path).unwrap(), before);
}

#[test]
fn a_changed_task_definition_blocks_before_approving_or_launching_either_observe() {
    let fixture = Fixture::new();
    fixture.state(CURRENT_MANAGED_GENERATION);
    let old: (&str, &[&str]) = (
        "printf x >> old-observed; test -f effect",
        &["append", "old-observed", "x", "exists", "effect"],
    );
    let apply: (&str, &[&str]) = (
        "printf x >> effect",
        &["append", "effect", "x", "exit", "0"],
    );
    profile(&fixture, json!({"job": task(&fixture, old, apply)}));
    run(&fixture, "apply", &["--yes", "--allow-observe"], 0);
    let changed: (&str, &[&str]) = (
        "printf x >> new-observed; exit 2",
        &["append", "new-observed", "x", "exit", "2"],
    );
    profile(&fixture, json!({"job": task(&fixture, changed, apply)}));
    let before = fixture.snapshot();
    for (command, flags) in [
        ("plan", &["--allow-observe"][..]),
        ("apply", &["--dry-run", "--allow-observe"]),
        ("apply", &["--yes", "--allow-observe"]),
        ("apply", &["--yes"]),
    ] {
        let report = run(&fixture, command, flags, 2);
        assert_contains(&report, &["DefinitionChanged"]);
        assert!(
            !report.contains("Task observations requesting permission"),
            "{report}"
        );
        assert_eq!(fixture.snapshot(), before);
    }
}

#[test]
fn running_release_approves_old_and_readded_observes_before_recovery() {
    let fixture = Fixture::new();
    fixture.state(CURRENT_MANAGED_GENERATION);
    let old = task(
        &fixture,
        (
            "printf x >> old-observed; test -f old-effect",
            &["append", "old-observed", "x", "exists", "old-effect"],
        ),
        (
            "printf old > old-effect",
            &["write", "old-effect", "old", "exit", "0"],
        ),
    );
    let new = task(
        &fixture,
        (
            "printf x >> new-observed; test -f new-effect",
            &["append", "new-observed", "x", "exists", "new-effect"],
        ),
        (
            "printf new >> new-effect",
            &["append", "new-effect", "new", "exit", "0"],
        ),
    );
    profile(&fixture, json!({"old": old}));
    run(&fixture, "apply", &["--yes", "--allow-observe"], 0);

    let state_path = fixture.root.join(STATE);
    let mut state: Value = serde_json::from_slice(&fs::read(&state_path).unwrap()).unwrap();
    state["active_operation"] = running_release_operation(&state["resources"]["base/old"]);
    fs::write(&state_path, serde_json::to_vec(&state).unwrap()).unwrap();
    profile(&fixture, json!({"old": new}));

    let before = fixture.snapshot();
    run(&fixture, "apply", &["--yes"], 2);
    assert_eq!(fixture.snapshot(), before);

    let report = run(&fixture, "apply", &["--yes", "--allow-observe"], 0);
    assert_contains(
        &report,
        &[
            "prior operation recovery: interrupted-release",
            "1 committed actions",
        ],
    );
    let approval_rows: Vec<_> = report
        .lines()
        .filter(|line| line.trim_start().starts_with("base/old |"))
        .collect();
    assert_eq!(approval_rows.len(), 2, "{report}");
    for marker in ["old-observed", "new-observed"] {
        assert!(
            approval_rows.iter().any(|line| line.contains(marker)),
            "{report}"
        );
    }
    let home = fixture.root.join("home");
    assert_eq!(fs::read(home.join("old-effect")).unwrap(), b"old");
    assert_eq!(fs::read(home.join("new-effect")).unwrap(), b"new");
    assert_eq!(
        fs::read(home.join("old-observed")).unwrap().len(),
        before[Path::new("home/old-observed")].len() + 1
    );
    let after: Value = serde_json::from_slice(&fs::read(state_path).unwrap()).unwrap();
    assert!(after["active_operation"].is_null());
    assert_ne!(
        after["resources"]["base/old"]["definition_hash"],
        state["resources"]["base/old"]["definition_hash"]
    );
}

#[test]
fn concurrent_cli_rejects_a_visible_runtime_candidate_while_publication_is_marked() {
    let fixture = Fixture::new();
    fixture.state(CURRENT_MANAGED_GENERATION);
    let observe: (&str, &[&str]) = (
        "printf x >> observed; test -f effect",
        &["append", "observed", "x", "exists", "effect"],
    );
    let apply: (&str, &[&str]) = ("printf x > effect", &["write", "effect", "x", "exit", "0"]);
    profile(&fixture, json!({"job": task(&fixture, observe, apply)}));
    run(&fixture, "apply", &["--yes", "--allow-observe"], 0);
    let state: Value =
        serde_json::from_slice(&fs::read(fixture.root.join(STATE)).unwrap()).unwrap();
    let effect = &state["resources"]["base/job"]["effect"];
    let parent = fixture.root.join("runtime-config/loadout");
    fs::create_dir_all(&parent).unwrap();
    let publication = parent.join(".loadout-runtime-publication");
    let pending = parent.join(".loadout-runtime-publication-pending");
    fs::write(&publication, []).unwrap();
    fs::write(&pending, []).unwrap();
    fs::write(
        parent.join("loadout.yaml"),
        serde_yaml::to_string(&json!({
            "schema_version": 2,
            "config_path": effect["environment_config"],
            "task_observe_approvals": [{
                "environment_config": effect["environment_config"],
                "resource_id": "base/job",
                "observe_hash": effect["observe_hash"]
            }]
        }))
        .unwrap(),
    )
    .unwrap();

    fs::create_dir_all(fixture.root.join("alternate/profiles")).unwrap();
    fs::write(
        fixture.root.join("alternate/config.yaml"),
        "schema_version: 2\ndefault_profile: base\nprofile_discovery: { paths: [profiles] }\nstores: {}\n",
    ).unwrap();
    fs::write(
        fixture.root.join("alternate/profiles/base.yaml"),
        current_profile("id: base\nresources: {}\n"),
    )
    .unwrap();

    for marker in [publication, pending] {
        let before = fixture.snapshot();
        let report = run(&fixture, "plan", &[], 1);
        assert_contains(
            &report,
            &["runtime publication is in progress or unresolved"],
        );
        for args in [
            &["plan"][..],
            &["config", "use", "../alternate/config.yaml", "--yes"],
        ] {
            let output = fixture.run(args);
            assert_eq!(output.status.code(), Some(1), "{}", text(&output));
            assert_contains(
                &text(&output),
                &["runtime publication is in progress or unresolved"],
            );
        }
        assert_eq!(fixture.snapshot(), before);
        // The second pass represents an interrupted publisher after unlinking its primary marker.
        fs::remove_file(marker).unwrap();
    }
}

#[cfg(unix)]
#[test]
fn validate_reads_runtime_through_a_search_only_directory() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::new();
    fixture.profile("base", CURRENT_MANAGED_GENERATION);
    let output = fixture.run(&["config", "use", CONFIG, "--yes"]);
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
    let parent = fixture.root.join("runtime-config/loadout");
    let original_permissions = fs::metadata(&parent).unwrap().permissions();
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o111)).unwrap();
    let output = fixture.run(&["validate"]);
    fs::set_permissions(&parent, original_permissions).unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
}

#[cfg(unix)]
#[path = "task_acceptance/adoption.rs"]
mod adoption;
