use super::*;

const LOCK: &str = "state/loadout/state.lock";

fn fixture() -> Fixture {
    let fixture = Fixture::new();
    fixture.state(CURRENT_MANAGED_GENERATION);
    for directory in ["portable/store/dir", "temp"] {
        fs::create_dir_all(fixture.root.join(directory)).unwrap();
    }
    let config = fixture.root.join("portable/config.yaml");
    let config_text = fs::read_to_string(&config).unwrap();
    fs::write(
        config,
        config_text.replace(
            "stores: {}",
            "stores: {files: {type: local, properties: {path: store}}}",
        ),
    )
    .unwrap();
    fixture
}

fn job(fixture: &Fixture, name: &str) -> Value {
    task(
        fixture,
        (&format!("test -f {name}"), &["exists", name]),
        (
            &format!("printf applied > {name}"),
            &["write", name, "applied"],
        ),
    )
}

fn updater(fixture: &Fixture, command: (&str, &[&str])) -> Value {
    task(fixture, command, command)["properties"]["apply"].clone()
}

fn command(fixture: &Fixture) -> Command {
    let mut command = fixture.command();
    let temp = fixture.root.join("temp");
    command
        .args(["update", "--config", CONFIG])
        .env("TMPDIR", &temp)
        .env("TMP", &temp)
        .env("TEMP", &temp);
    command
}

fn update(fixture: &Fixture, flags: &[&str], expected: i32) -> Output {
    let mut command = command(fixture);
    command.args(flags);
    let output = child::run(command, &fixture.root);
    assert_eq!(
        output.status.code(),
        Some(expected),
        "{flags:?}\n{}",
        text(&output)
    );
    output
}

fn state(fixture: &Fixture) -> Value {
    serde_json::from_slice(&fs::read(fixture.root.join(STATE)).unwrap()).unwrap()
}

#[cfg(unix)]
fn snapshot_while_running(fixture: &Fixture) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut snapshot = fixture.snapshot();
    snapshot.retain(|path, _| {
        !path
            .iter()
            .next()
            .is_some_and(|name| name.to_string_lossy().starts_with(".child-output-"))
    });
    snapshot
}

fn file(kind: &str, operation: &str, source: &str, target: &str) -> Value {
    json!({"type": "file", "properties": {
        "kind": kind, "operation": operation,
        "source": {"store": "files", "path": source}, "target": target
    }})
}

#[test]
fn update_runs_candidates_in_order_and_preserves_managed_facts() {
    let fixture = fixture();
    let mut tasks = json!({
        "a": job(&fixture, "effect-a"),
        "b": job(&fixture, "effect-b"),
        "c": job(&fixture, "effect-c")
    });
    tasks["b"]["depends_on"] = json!(["a"]);
    tasks["c"]["depends_on"] = json!(["b"]);
    profile(&fixture, tasks.clone());
    run(&fixture, "apply", &["--allow-observe", "--yes"], 0);
    let original = state(&fixture);
    let before = fixture.snapshot();
    let empty = update(&fixture, &["--yes"], 0);
    assert_contains(&text(&empty), &["No declared updates"]);
    assert_eq!(fixture.snapshot(), before);

    fs::write(fixture.root.join("portable/store/file"), "file payload").unwrap();
    tasks["a"]["properties"]["update"] = updater(
        &fixture,
        ("printf a >> updates", &["append", "updates", "a"]),
    );
    tasks["c"]["properties"]["update"] = updater(
        &fixture,
        ("printf c >> updates", &["append", "updates", "c"]),
    );
    for (id, kind, operation, source) in [
        ("file-link", "file", "link", "file"),
        ("file-copy", "file", "copy", "file"),
        ("directory-link", "directory", "link", "dir"),
        ("directory-copy", "directory", "copy", "dir"),
    ] {
        tasks[id] = file(kind, operation, source, &format!("~/{id}"));
    }
    profile(&fixture, tasks);

    let before = fixture.snapshot();
    let preview = update(&fixture, &["--dry-run", "--allow-observe"], 0);
    let preview = String::from_utf8(preview.stdout).unwrap();
    let first = preview.find("base/a").expect("missing first candidate");
    let last = preview.find("base/c").expect("missing last candidate");
    assert!(first < last, "{preview}");
    assert_eq!(fixture.snapshot(), before);

    update(&fixture, &["--yes"], 2);
    assert_eq!(fixture.snapshot(), before);
    update(&fixture, &["--yes", "--allow-observe"], 0);
    assert_eq!(fs::read(fixture.root.join("home/updates")).unwrap(), b"ac");
    assert_eq!(state(&fixture), original);
    for id in ["file-link", "file-copy", "directory-link", "directory-copy"] {
        assert!(!fixture.root.join("home").join(id).exists(), "{id}");
    }
}

#[test]
fn uncertain_update_blocks_commands_and_resolves_with_retained_known() {
    let fixture = fixture();
    let job = |name: &str| {
        task(
            &fixture,
            (
                &format!("printf o >> observes; test -f {name}"),
                &["append", "observes", "o", "exists", name],
            ),
            (
                &format!("printf applied > {name}"),
                &["write", name, "applied"],
            ),
        )
    };
    let mut tasks = json!({
        "a": job("effect-a"),
        "b": job("effect-b"),
        "c": job("effect-c"),
        "z": job("effect-z")
    });
    tasks["b"]["depends_on"] = json!(["a"]);
    tasks["c"]["depends_on"] = json!(["b"]);
    profile(&fixture, tasks.clone());
    run(&fixture, "apply", &["--allow-observe", "--yes"], 0);
    let original = state(&fixture);

    tasks["a"]["properties"]["update"] = updater(
        &fixture,
        (
            "printf a >> updates; exit 3",
            &["append", "updates", "a", "exit", "3"],
        ),
    );
    for id in ["c", "z"] {
        tasks[id]["properties"]["update"] = updater(
            &fixture,
            ("printf later >> updates", &["append", "updates", "later"]),
        );
    }
    profile(&fixture, tasks);
    let config = fixture.root.join("portable/config.yaml");
    let alternate = fixture.root.join("portable").join("alternate.yaml");
    fs::copy(&config, &alternate).unwrap();
    runtime_approval(&fixture, config.to_str().unwrap(), "base/a");
    let output = fixture.run(&[
        "update",
        "--config",
        alternate.to_str().unwrap(),
        "--allow-observe",
        "--yes",
    ]);
    assert_eq!(output.status.code(), Some(1), "{}", text(&output));
    assert_eq!(fs::read(fixture.root.join("home/updates")).unwrap(), b"a");

    let uncertain = state(&fixture);
    assert_eq!(uncertain["resources"], original["resources"]);
    assert_eq!(
        uncertain["applied_lifecycle_topology"],
        original["applied_lifecycle_topology"]
    );
    let operation = &uncertain["active_operation"];
    let operation_id = operation["id"].as_str().unwrap();
    assert_eq!(operation["actions"]["base/a"]["kind"], "update_task");
    assert_eq!(operation["actions"]["base/a"]["status"], "uncertain");
    assert_eq!(
        operation["actions"]["base/a"]["environment_config"],
        json!(alternate)
    );
    assert_eq!(
        operation["skip_reasons"]["base/c"],
        json!({"kind": "dependency", "blocking_action_id": "base/a"})
    );
    assert_eq!(
        operation["skip_reasons"]["base/z"],
        json!({"kind": "global_abort", "initiating_action_id": "base/a"})
    );
    let before = fixture.snapshot();
    update(&fixture, &["--allow-observe", "--yes"], 2);
    update(&fixture, &["--allow-observe", "--dry-run"], 2);
    assert_eq!(fixture.snapshot(), before);

    for subcommand in ["status", "diff"] {
        let report = run_output(
            &fixture,
            subcommand,
            &["--format", "json", "--allow-observe"],
            0,
        );
        let report: Value = serde_json::from_slice(&report.stdout).unwrap();
        assert_eq!(report["format_version"], FORMAT_VERSION);
        assert_eq!(report["active_operation"]["operation_id"], operation_id);
        let actions = report["active_operation"]["actions"].as_array().unwrap();
        assert_eq!(actions.len(), 3);
        for (action, id) in actions.iter().zip(["base/a", "base/c", "base/z"]) {
            assert_eq!(action["action_id"], id);
            assert_eq!(action["kind"], "update_task");
        }
        assert_eq!(actions[0]["status"], "uncertain");
        let report = run(&fixture, subcommand, &["--allow-observe"], 0);
        assert_contains(&report, &["update_task", "uncertain"]);
    }
    assert_eq!(state(&fixture), uncertain);
    let preview = run(
        &fixture,
        "resolve",
        &[operation_id, "base/a", "--allow-observe"],
        0,
    );
    assert_contains(&preview, &["keep-known", "Satisfied"]);
    let before = fixture.snapshot();
    run(
        &fixture,
        "resolve",
        &[
            operation_id,
            "base/a",
            "--as",
            "forget-known",
            "--allow-observe",
            "--yes",
        ],
        2,
    );
    run(
        &fixture,
        "resolve",
        &[operation_id, "base/a", "--as", "keep-known", "--yes"],
        2,
    );
    assert_eq!(fixture.snapshot(), before);

    run(
        &fixture,
        "resolve",
        &[
            operation_id,
            "base/a",
            "--as",
            "keep-known",
            "--allow-observe",
            "--yes",
        ],
        0,
    );
    let resolved = state(&fixture);
    assert!(resolved["active_operation"].is_null());
    assert_eq!(resolved["resources"], original["resources"]);
    assert_eq!(
        resolved["applied_lifecycle_topology"],
        original["applied_lifecycle_topology"]
    );
    let audit = &resolved["manual_resolutions"][0];
    assert_eq!(audit["choice"], "keep-known");
    assert_eq!(
        audit["known_delta"]["before"],
        audit["known_delta"]["after"]
    );
    let action = &audit["resolution_context"]["operation_after"]["actions"]["base/a"];
    assert_eq!(action["status"], "resolved");
    assert!(action["verified_outcome"].is_null());
    run(&fixture, "diff", &["--allow-observe"], 0);
    assert_eq!(fs::read(fixture.root.join("home/updates")).unwrap(), b"a");
}

#[test]
fn contended_update_stops_before_reading_state_or_launching_observe() {
    let fixture = fixture();
    let mut job = task(
        &fixture,
        (
            "printf observe > observed; exit 1",
            &["write", "observed", "observe", "exit", "1"],
        ),
        ("exit 0", &["exit", "0"]),
    );
    job["properties"]["update"] = job["properties"]["apply"].clone();
    profile(&fixture, json!({"job": job}));
    fs::write(fixture.root.join(STATE), b"broken state").unwrap();
    let lock = fs::File::create(fixture.root.join(LOCK)).unwrap();
    let before = fixture.snapshot();
    lock.try_lock().unwrap();
    let output = update(&fixture, &["--allow-observe", "--yes"], 2);
    drop(lock);
    assert_contains(&text(&output), &["state lock is already held"]);
    assert_eq!(fixture.snapshot(), before);
    assert!(!fixture.root.join("home/observed").exists());
}

#[test]
fn update_rechecks_an_unchanged_prerequisite_after_a_prior_update() {
    let fixture = fixture();
    let mut tasks = json!({
        "a": job(&fixture, "effect-a"),
        "b": job(&fixture, "effect-b"),
        "c": job(&fixture, "effect-c")
    });
    tasks["b"]["depends_on"] = json!(["a"]);
    tasks["c"]["depends_on"] = json!(["b"]);
    profile(&fixture, tasks.clone());
    run(&fixture, "apply", &["--allow-observe", "--yes"], 0);
    let original = state(&fixture);

    tasks["a"]["properties"]["update"] = updater(
        &fixture,
        (
            "printf a >> updates; rm effect-b",
            &["append", "updates", "a", "remove", "effect-b"],
        ),
    );
    tasks["c"]["properties"]["update"] = updater(
        &fixture,
        ("printf c >> updates", &["append", "updates", "c"]),
    );
    profile(&fixture, tasks);
    let output = update(&fixture, &["--allow-observe", "--yes"], 1);
    let report = text(&output);
    assert_contains(&report, &["base/c", "base/b"]);
    assert_eq!(fs::read(fixture.root.join("home/updates")).unwrap(), b"a");
    assert_eq!(state(&fixture), original);
}

#[cfg(unix)]
fn script(
    fixture: &Fixture,
    path: &str,
    helpers: &[&str],
    interpreter: &[&str],
    args: &[&str],
) -> Value {
    json!({
        "run": {"script": {
            "source": {"store": "files", "path": path},
            "helpers": helpers.iter().map(|path| json!({"store": "files", "path": path})).collect::<Vec<_>>(),
            "interpreter": {"executable": "/bin/sh", "arguments": interpreter},
            "arguments": args,
        }},
        "working_directory": fixture.root.join("home")
    })
}

#[cfg(target_os = "linux")]
struct CreationWatch(std::os::fd::OwnedFd);

#[cfg(target_os = "linux")]
impl CreationWatch {
    fn start(fixture: &Fixture) -> Self {
        use std::{
            ffi::CString,
            os::{
                fd::{AsRawFd, FromRawFd},
                unix::ffi::OsStrExt,
            },
        };

        // SAFETY: inotify_init1 returns an owned descriptor on success.
        let fd = unsafe { libc::inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK) };
        assert!(fd >= 0, "{}", std::io::Error::last_os_error());
        // SAFETY: fd is valid and uniquely owned after a successful inotify_init1.
        let fd = unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) };
        let mut directories = vec![fixture.root.join("temp"), fixture.root.join("state")];
        while let Some(directory) = directories.pop() {
            let canonical = CString::new(directory.as_os_str().as_bytes()).unwrap();
            // SAFETY: the descriptor is open and canonical is a NUL-terminated pathname.
            let wd = unsafe {
                libc::inotify_add_watch(
                    fd.as_raw_fd(),
                    canonical.as_ptr(),
                    libc::IN_CREATE | libc::IN_MOVED_TO,
                )
            };
            assert!(
                wd >= 0,
                "{}: {}",
                directory.display(),
                std::io::Error::last_os_error()
            );
            directories.extend(
                fs::read_dir(directory)
                    .unwrap()
                    .map(|entry| entry.unwrap())
                    .filter(|entry| entry.file_type().unwrap().is_dir())
                    .map(|entry| entry.path()),
            );
        }
        Self(fd)
    }

    fn assert_no_creations(self) {
        use std::os::fd::AsRawFd;

        let mut buffer = [0_u8; 8192];
        // SAFETY: the descriptor is open and the provided buffer is valid for buffer.len() bytes.
        let read =
            unsafe { libc::read(self.0.as_raw_fd(), buffer.as_mut_ptr().cast(), buffer.len()) };
        assert_eq!(
            read,
            -1,
            "created paths under temp or state: {}",
            String::from_utf8_lossy(&buffer)
        );
        assert_eq!(
            std::io::Error::last_os_error().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }
}

#[cfg(unix)]
fn check_preview(fixture: &Fixture, expected: i32) -> Output {
    let before = fixture.snapshot();
    #[cfg(target_os = "linux")]
    let watch = CreationWatch::start(fixture);
    let mut command = command(fixture);
    command.args(["--dry-run", "--allow-observe"]).env(
        "LOADOUT_TEST_UPDATE_CONFIG",
        "private-value-from-environment",
    );
    let output = child::run(command, &fixture.root);
    assert_eq!(output.status.code(), Some(expected), "{}", text(&output));
    #[cfg(target_os = "linux")]
    watch.assert_no_creations();
    assert_eq!(fixture.snapshot(), before);
    assert!(!fixture.root.join("home/update-launched").exists());
    output
}

#[cfg(unix)]
#[test]
fn script_dry_run_uses_known_observe_bundle_and_creates_no_temporary_files() {
    let fixture = fixture();
    let store = fixture.root.join("portable/store");
    fs::create_dir(store.join("scripts")).unwrap();
    fs::write(
        store.join("scripts/check.sh"),
        r#"if [ -f require-known-bundle ]; then
    case "$0" in
        */state/loadout/resources/*) ;;
        *) exit 2 ;;
    esac
fi
. "${0%/*}/check-helper.sh"
printf observe-process-output
check
"#,
    )
    .unwrap();
    fs::write(
        store.join("scripts/check-helper.sh"),
        "check() { test -f effect; }",
    )
    .unwrap();
    fs::write(
        store.join("scripts/refresh tools.sh"),
        "printf invoked > update-launched",
    )
    .unwrap();
    fs::write(store.join("scripts/refresh-helper.sh"), "helper=one").unwrap();
    let mut job = job(&fixture, "effect");
    job["properties"]["observe"] = script(
        &fixture,
        "scripts/check.sh",
        &["scripts/check-helper.sh"],
        &[],
        &[],
    );
    profile(&fixture, json!({"job": job}));
    run(&fixture, "apply", &["--allow-observe", "--yes"], 0);
    fs::write(fixture.root.join("home/require-known-bundle"), "").unwrap();
    job["properties"]["update"] = script(
        &fixture,
        "scripts/refresh tools.sh",
        &["scripts/refresh-helper.sh"],
        &["-e"],
        &["last argument"],
    );
    job["properties"]["update"]["inherit_env"] = json!(["LOADOUT_TEST_UPDATE_CONFIG"]);
    profile(&fixture, json!({"job": job}));

    let lock = fs::File::options()
        .read(true)
        .write(true)
        .open(fixture.root.join(LOCK))
        .unwrap();
    lock.try_lock().unwrap();
    let output = check_preview(&fixture, 0);
    drop(lock);
    let report = text(&output);
    assert_contains(
        &report,
        &[
            "base/job",
            r#""-e","<update-bundle>/scripts/refresh tools.sh","last argument""#,
        ],
    );
    assert!(!report.contains("observe-process-output"), "{report}");
    assert!(
        !report.contains("private-value-from-environment"),
        "{report}"
    );

    for missing in ["scripts/refresh-helper.sh", "scripts/refresh tools.sh"] {
        let path = store.join(missing);
        let bytes = fs::read(&path).unwrap();
        fs::remove_file(&path).unwrap();
        let rejection = check_preview(&fixture, 2);
        assert_contains(&text(&rejection), &["base/job", missing]);
        fs::write(path, bytes).unwrap();
    }

    let before = fixture.snapshot();
    let mut command = command(&fixture);
    command.arg("--dry-run").env(
        "LOADOUT_TEST_UPDATE_CONFIG",
        "private-value-from-environment",
    );
    let mut terminal = child::Terminal::start(command, &fixture.root, true, true);
    terminal.wait_for_prompt("Allow observations? [d]eny / [o]nce: ");
    terminal.answer(b"always\n");
    let (output, transcript) = terminal.finish();
    assert_eq!(
        output.status.code(),
        Some(2),
        "{}\n{transcript}",
        text(&output)
    );
    assert!(!transcript.contains("[a]lways"), "{transcript}");
    assert_eq!(fixture.snapshot(), before);
}

fn runtime_approval(fixture: &Fixture, selected: &str, resource_id: &str) -> PathBuf {
    let document = state(fixture);
    let known = &document["resources"][resource_id]["effect"];
    let runtime = fixture.root.join("runtime-config/loadout/loadout.yaml");
    fs::create_dir_all(runtime.parent().unwrap()).unwrap();
    fs::write(
        &runtime,
        serde_yaml::to_string(&json!({
            "schema_version": 2,
            "config_path": selected,
            "task_observe_approvals": [{
                "environment_config": known["environment_config"],
                "resource_id": resource_id,
                "observe_hash": known["observe_hash"],
            }]
        }))
        .unwrap(),
    )
    .unwrap();
    runtime
}

#[test]
fn update_observe_approval_is_scoped_to_the_selected_config() {
    let fixture = fixture();
    let mut job = job(&fixture, "effect");
    profile(&fixture, json!({"job": job}));
    run(&fixture, "apply", &["--allow-observe", "--yes"], 0);
    job["properties"]["update"] = updater(
        &fixture,
        (
            "printf invoked > update-launched",
            &["write", "update-launched", "invoked"],
        ),
    );
    profile(&fixture, json!({"job": job}));
    let config = fixture.root.join("portable/config.yaml");
    let alternate = fixture.root.join("portable").join("alternate.yaml");
    fs::copy(&config, &alternate).unwrap();
    runtime_approval(&fixture, config.to_str().unwrap(), "base/job");

    let before = fixture.snapshot();
    update(&fixture, &["--dry-run"], 0);
    let alternate = fixture.run(&[
        "update",
        "--config",
        alternate.to_str().unwrap(),
        "--dry-run",
    ]);
    assert_eq!(alternate.status.code(), Some(2), "{}", text(&alternate));
    assert_contains(&text(&alternate), &["base/job"]);
    assert_eq!(fixture.snapshot(), before);
}

#[cfg(unix)]
#[test]
fn update_confirmation_rejects_decline_eof_and_changed_inputs() {
    const PROMPT: &str = "Apply this update? [y/N] ";
    let fixture = fixture();
    let mut job = job(&fixture, "effect");
    profile(&fixture, json!({"job": job}));
    run(&fixture, "apply", &["--allow-observe", "--yes"], 0);
    let script_path = fixture.root.join("portable/store/update.sh");
    let original_script = "printf invoked > update-launched";
    fs::write(&script_path, original_script).unwrap();
    job["properties"]["update"] = script(&fixture, "update.sh", &[], &[], &[]);
    profile(&fixture, json!({"job": job}));

    for input in [b"n\n".as_slice(), b"\x04".as_slice()] {
        let before = fixture.snapshot();
        let mut command = command(&fixture);
        command.arg("--allow-observe");
        let mut terminal = child::Terminal::start(command, &fixture.root, true, true);
        terminal.wait_for_prompt(PROMPT);
        terminal.answer(input);
        let (output, transcript) = terminal.finish();
        assert_eq!(
            output.status.code(),
            Some(2),
            "{}\n{transcript}",
            text(&output)
        );
        assert_eq!(fixture.snapshot(), before);
    }

    let mut command = command(&fixture);
    command.arg("--allow-observe");
    let mut terminal = child::Terminal::start(command, &fixture.root, true, true);
    terminal.wait_for_prompt(PROMPT);
    fs::write(&script_path, "printf edited > update-launched").unwrap();
    let changed = snapshot_while_running(&fixture);
    terminal.answer(b"y\n");
    let (output, transcript) = terminal.finish();
    assert_eq!(
        output.status.code(),
        Some(2),
        "{}\n{transcript}",
        text(&output)
    );
    assert_eq!(fixture.snapshot(), changed);
    fs::write(&script_path, original_script).unwrap();

    let config = fixture.root.join("portable/config.yaml");
    let alternate = fixture.root.join("portable").join("alternate.yaml");
    fs::copy(&config, &alternate).unwrap();
    runtime_approval(&fixture, config.to_str().unwrap(), "base/job");
    let mut command = fixture.command();
    command.arg("update");
    let mut terminal = child::Terminal::start(command, &fixture.root, true, true);
    terminal.wait_for_prompt(PROMPT);
    runtime_approval(&fixture, alternate.to_str().unwrap(), "base/job");
    let changed = snapshot_while_running(&fixture);
    terminal.answer(b"y\n");
    let (output, transcript) = terminal.finish();
    assert_eq!(
        output.status.code(),
        Some(2),
        "{}\n{transcript}",
        text(&output)
    );
    assert_eq!(fixture.snapshot(), changed);
    assert!(!fixture.root.join("home/update-launched").exists());
}

#[test]
fn apply_commits_verified_update_before_checking_fresh_plan_approvals() {
    for remove_desired in [false, true] {
        let fixture = fixture();
        let mut job = task(
            &fixture,
            (
                "printf o >> observes; test -f effect",
                &["append", "observes", "o", "exists", "effect"],
            ),
            ("printf applied > effect", &["write", "effect", "applied"]),
        );
        profile(&fixture, json!({"job": job}));
        run(&fixture, "apply", &["--allow-observe", "--yes"], 0);
        let original = state(&fixture);
        let config = fixture.root.join("portable/config.yaml");
        let alternate = fixture.root.join("portable").join("alternate.yaml");
        fs::copy(&config, &alternate).unwrap();
        let observe_log = fixture.root.join("home/observes");
        let normal_observe_count = if remove_desired {
            0
        } else {
            runtime_approval(&fixture, config.to_str().unwrap(), "base/job");
            let before = fs::read(&observe_log).unwrap().len();
            run(&fixture, "apply", &["--yes"], 0);
            fs::read(&observe_log).unwrap().len() - before
        };

        job["properties"]["update"] = updater(
            &fixture,
            (
                "printf attempt >> updates; exit 3",
                &["append", "updates", "attempt", "exit", "3"],
            ),
        );
        profile(&fixture, json!({"job": job}));
        let interrupted = fixture.run(&[
            "update",
            "--config",
            alternate.to_str().unwrap(),
            "--allow-observe",
            "--yes",
        ]);
        assert_eq!(interrupted.status.code(), Some(1), "{}", text(&interrupted));
        let mut checkpoint = state(&fixture);
        let recorded = &mut checkpoint["active_operation"]["actions"]["base/job"];
        assert_eq!(recorded["status"], "uncertain");
        assert_ne!(
            recorded["environment_config"],
            original["resources"]["base/job"]["effect"]["environment_config"]
        );
        assert_eq!(recorded["launch_attempted"], true);
        // Model an interrupted launch and then the later durable verification boundary.
        recorded["status"] = json!("running");
        let operation_id = checkpoint["active_operation"]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        job["properties"].as_object_mut().unwrap().remove("update");
        if remove_desired {
            profile(&fixture, json!({}));
            fs::write(
                fixture.root.join(STATE),
                serde_json::to_vec(&checkpoint).unwrap(),
            )
            .unwrap();
            let before = fixture.snapshot();
            let blocked = run(&fixture, "apply", &["--yes"], 2);
            assert_contains(&blocked, &["unapproved"]);
            assert!(!blocked.contains("prior operation recovery"));
            assert_eq!(fixture.snapshot(), before);

            let observe_before = fs::read(&observe_log).unwrap();
            let blocked = run(&fixture, "apply", &["--allow-observe", "--yes"], 2);
            assert_contains(&blocked, &["Running -> Uncertain", "unresolved operation"]);
            assert_eq!(fs::read(&observe_log).unwrap(), observe_before);
            let recovered = state(&fixture);
            assert_eq!(
                recovered["active_operation"]["actions"]["base/job"]["status"],
                "uncertain"
            );
            assert_eq!(recovered["resources"], original["resources"]);
            assert_eq!(
                fs::read(fixture.root.join("home/updates")).unwrap(),
                b"attempt"
            );
        } else {
            profile(&fixture, json!({"job": job}));
        }
        checkpoint["active_operation"]["actions"]["base/job"]["verified_outcome"] = json!({
            "exit_code": 0, "post_observation": {"kind": "satisfied"}, "managed_data": {}
        });
        fs::write(
            fixture.root.join(STATE),
            serde_json::to_vec(&checkpoint).unwrap(),
        )
        .unwrap();

        let before = fs::read(&observe_log).unwrap().len();
        let report = run(
            &fixture,
            "apply",
            &["--yes"],
            if remove_desired { 2 } else { 0 },
        );
        assert_contains(
            &report,
            &[
                "prior operation recovery",
                &operation_id,
                "Running -> Succeeded",
            ],
        );
        if remove_desired {
            assert_contains(&report, &["unapproved"]);
        } else {
            assert_contains(&report, &["No changes. Already satisfied: 1"]);
        }
        assert_eq!(
            fs::read(&observe_log).unwrap().len() - before,
            normal_observe_count
        );
        assert_eq!(
            fs::read(fixture.root.join("home/updates")).unwrap(),
            b"attempt"
        );
        assert_eq!(state(&fixture), original);

        if remove_desired {
            runtime_approval(&fixture, config.to_str().unwrap(), "base/job");
            run(&fixture, "apply", &["--yes"], 0);
            assert!(state(&fixture)["resources"].get("base/job").is_none());
            assert_eq!(
                fs::read(fixture.root.join("home/effect")).unwrap(),
                b"applied"
            );
        }
    }
}

#[test]
fn native_update_timeout_retains_known_and_stops_the_child() {
    let fixture = fixture();
    let mut job = job(&fixture, "effect");
    profile(&fixture, json!({"job": job}));
    run(&fixture, "apply", &["--allow-observe", "--yes"], 0);
    let before = state(&fixture);
    job["properties"]["update"] = updater(
        &fixture,
        (
            "printf started > launched; printf '%s%s' private- output; sleep 5; printf late > late",
            &[
                "lock-and-write",
                "launched",
                "started",
                "stdout",
                "private-",
                "0",
                "output",
                "sleep",
                "5",
                "write",
                "late",
                "late",
            ],
        ),
    );
    job["properties"]["update"]["timeout_seconds"] = json!(1);
    profile(&fixture, json!({"job": job}));

    let output = text(&update(&fixture, &["--allow-observe", "--yes"], 1));
    assert_contains(&output, &["timeout", "uncertain"]);
    assert!(!output.contains("private-output"));
    assert!(fixture.root.join("home/launched").is_file());
    assert!(!fixture.root.join("home/late").exists());
    #[cfg(windows)]
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(fixture.root.join("home/launched"))
        .unwrap()
        .try_lock()
        .expect("the timed-out update must release its lock");

    let after = state(&fixture);
    assert_eq!(before["resources"], after["resources"]);
    assert_eq!(
        before["applied_lifecycle_topology"],
        after["applied_lifecycle_topology"]
    );
    let action = &after["active_operation"]["actions"]["base/job"];
    assert_eq!(action["status"], "uncertain");
    assert_eq!(action["launch_attempted"], true);
    assert_eq!(action["verified_outcome"], Value::Null);
}

#[cfg(unix)]
#[test]
fn update_reobserves_its_target_after_observing_prerequisites() {
    let fixture = fixture();
    let mut tasks = json!({
        "first": job(&fixture, "effect-first"),
        "prerequisite": task(
            &fixture,
            (
                "if test -f external-drift; then rm -f effect-second; fi; test -f effect-prerequisite",
                &[],
            ),
            ("printf applied > effect-prerequisite", &[]),
        ),
        "second": job(&fixture, "effect-second"),
    });
    tasks["second"]["depends_on"] = json!(["prerequisite"]);
    profile(&fixture, tasks.clone());
    run(&fixture, "apply", &["--allow-observe", "--yes"], 0);
    let original = state(&fixture);
    tasks["first"]["properties"]["update"] =
        updater(&fixture, ("printf started > external-drift", &[]));
    tasks["second"]["properties"]["update"] =
        updater(&fixture, ("printf launched > unexpected-launch", &[]));
    profile(&fixture, tasks);

    let output = text(&update(&fixture, &["--allow-observe", "--yes"], 1));
    assert_contains(&output, &["base/second", "immediate recheck"]);
    assert!(fixture.root.join("home/external-drift").is_file());
    assert!(!fixture.root.join("home/effect-second").exists());
    assert!(!fixture.root.join("home/unexpected-launch").exists());
    assert_eq!(state(&fixture), original);
}

#[cfg(unix)]
#[test]
fn keep_known_rejects_observe_approval_revoked_during_confirmation() {
    let fixture = fixture();
    let mut job = task(
        &fixture,
        ("printf o >> observes; test -f effect", &[]),
        ("printf applied > effect", &[]),
    );
    profile(&fixture, json!({"job": job}));
    run(&fixture, "apply", &["--allow-observe", "--yes"], 0);
    job["properties"]["update"] = updater(&fixture, ("exit 3", &[]));
    profile(&fixture, json!({"job": job}));
    update(&fixture, &["--allow-observe", "--yes"], 1);
    let original = state(&fixture);
    let operation_id = original["active_operation"]["id"].as_str().unwrap();
    let config = fixture.root.join("portable").join("config.yaml");
    let runtime = runtime_approval(&fixture, config.to_str().unwrap(), "base/job");

    let mut command = fixture.command();
    command.args(["resolve", operation_id, "base/job", "--as", "keep-known"]);
    let mut terminal = child::Terminal::start(command, &fixture.root, true, true);
    terminal.wait_for_prompt("Apply this manual resolution? [y/N] ");
    fs::remove_file(runtime).unwrap();
    let observations_at_confirmation = fs::read(fixture.root.join("home/observes")).unwrap();
    terminal.answer(b"y\n");
    let (output, transcript) = terminal.finish();
    assert_eq!(
        output.status.code(),
        Some(2),
        "{}\n{transcript}",
        text(&output)
    );
    assert_eq!(
        fs::read(fixture.root.join("home/observes")).unwrap(),
        observations_at_confirmation
    );
    assert_eq!(state(&fixture), original);
}

#[test]
fn update_blocks_drift_changed_definition_and_stale_file_prerequisites() {
    let fixture = fixture();
    let store = fixture.root.join("portable").join("store");
    let source = store.join("source");
    let alternate = store.join("alternate");
    for path in [&source, &alternate] {
        fs::write(path, b"expected").unwrap();
    }
    let mut tasks = json!({
        "file": file("file", "copy", "source", "~/prerequisite"),
        "job": job(&fixture, "effect"),
    });
    tasks["job"]["depends_on"] = json!(["file"]);
    profile(&fixture, tasks.clone());
    run(&fixture, "apply", &["--allow-observe", "--yes"], 0);
    tasks["job"]["properties"]["update"] = updater(
        &fixture,
        (
            "printf launched > updates",
            &["write", "updates", "launched"],
        ),
    );
    profile(&fixture, tasks.clone());

    let target = fixture.root.join("home").join("prerequisite");
    fs::write(&target, b"drift").unwrap();
    let before = fixture.snapshot();
    let result = update(&fixture, &["--allow-observe", "--yes"], 2);
    assert_contains(&text(&result), &["base/file"]);
    assert_eq!(fixture.snapshot(), before);
    fs::write(&target, b"expected").unwrap();

    tasks["file"]["properties"]["source"]["path"] = json!("alternate");
    profile(&fixture, tasks.clone());
    let before = fixture.snapshot();
    let result = update(&fixture, &["--allow-observe", "--yes"], 2);
    assert_contains(&text(&result), &["base/file", "lacks Known"]);
    assert_eq!(fixture.snapshot(), before);

    tasks.as_object_mut().unwrap().remove("file");
    tasks["job"].as_object_mut().unwrap().remove("depends_on");
    profile(&fixture, tasks);
    let before = fixture.snapshot();
    let result = update(&fixture, &["--allow-observe", "--yes"], 2);
    assert_contains(
        &text(&result),
        &["base/file", "absent from default Desired"],
    );
    assert_eq!(fixture.snapshot(), before);
}

#[test]
fn update_only_checks_sources_of_file_prerequisites() {
    let fixture = fixture();
    let mut job = job(&fixture, "effect");
    profile(&fixture, json!({"job": job}));
    run(&fixture, "apply", &["--allow-observe", "--yes"], 0);
    let original = state(&fixture);
    let mut tasks = json!({
        "job": job,
        "link": file("file", "link", "missing", "~/missing-link"),
        "copy": file("file", "copy", "missing", "~/missing-copy"),
        "directory-link": file("directory", "link", "missing", "~/missing-directory-link"),
        "directory-copy": file("directory", "copy", "missing", "~/missing-directory-copy"),
    });
    profile(&fixture, tasks.clone());
    let before = fixture.snapshot();
    for flags in [&["--dry-run"][..], &["--yes"][..]] {
        let report = text(&update(&fixture, flags, 0));
        assert_contains(&report, &["No declared updates"]);
        assert_eq!(fixture.snapshot(), before);
    }
    job["properties"]["update"] = updater(
        &fixture,
        (
            "printf launched > updates",
            &["write", "updates", "launched"],
        ),
    );
    tasks["job"] = job;
    profile(&fixture, tasks.clone());
    let before = fixture.snapshot();
    update(&fixture, &["--dry-run", "--allow-observe"], 0);
    assert_eq!(fixture.snapshot(), before);
    update(&fixture, &["--yes", "--allow-observe"], 0);
    assert_eq!(state(&fixture), original);
    fs::remove_file(fixture.root.join("home/updates")).unwrap();

    for file in ["link", "copy", "directory-link", "directory-copy"] {
        tasks["job"]["depends_on"] = json!([file]);
        profile(&fixture, tasks.clone());
        let before = fixture.snapshot();
        for flags in [
            &["--dry-run", "--allow-observe"][..],
            &["--yes", "--allow-observe"][..],
        ] {
            let report = text(&update(&fixture, flags, 2));
            assert_contains(&report, &["missing"]);
            assert_eq!(fixture.snapshot(), before);
        }
    }
}

#[cfg(unix)]
#[test]
fn update_rechecks_file_prerequisites_after_the_candidate_observe() {
    use std::time::{Duration, Instant};

    let fixture = fixture();
    fs::write(fixture.root.join("portable/store/file"), "original").unwrap();
    let mut job = task(
        &fixture,
        (
            r#"if test -f pause; then
    case "$(/bin/cat ../state/loadout/state.json)" in
        *'"status"'*'"running"'*)
            : > observe-waiting
            while ! test -f observe-resume; do /bin/sleep 0.02; done
            ;;
    esac
fi
test -f effect"#,
            &[],
        ),
        ("printf applied > effect", &[]),
    );
    job["depends_on"] = json!(["file"]);
    let mut tasks = json!({
        "file": file("file", "copy", "file", "~/prerequisite"),
        "job": job,
    });
    profile(&fixture, tasks.clone());
    run(&fixture, "apply", &["--allow-observe", "--yes"], 0);
    let original = state(&fixture);
    tasks["job"]["properties"]["update"] =
        updater(&fixture, ("printf launched > unexpected-launch", &[]));
    profile(&fixture, tasks);
    fs::write(fixture.root.join("home/pause"), "").unwrap();

    let output = std::thread::scope(|scope| {
        let execution = scope.spawn(|| {
            let mut command = command(&fixture);
            command.args(["--yes", "--allow-observe"]);
            child::run(command, &fixture.root)
        });
        let deadline = Instant::now() + Duration::from_secs(8);
        while !fixture.root.join("home/observe-waiting").is_file() {
            if execution.is_finished() {
                let output = execution.join().unwrap();
                panic!(
                    "update exited before the candidate observe paused: {}",
                    text(&output)
                );
            }
            assert!(
                Instant::now() < deadline,
                "candidate observe did not reach the running action"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let current = state(&fixture);
        let action = &current["active_operation"]["actions"]["base/job"];
        assert_eq!(action["status"], "running");
        assert_eq!(action["launch_attempted"], false);
        fs::write(fixture.root.join("home/prerequisite"), "drift").unwrap();
        fs::write(fixture.root.join("home/observe-resume"), "").unwrap();
        execution.join().unwrap()
    });

    let report = text(&output);
    assert_eq!(output.status.code(), Some(1), "{report}");
    assert_contains(&report, &["base/file", "immediate recheck"]);
    assert_eq!(state(&fixture), original);
    assert!(!fixture.root.join("home/unexpected-launch").exists());
    assert_eq!(
        fs::read(fixture.root.join("home/prerequisite")).unwrap(),
        b"drift"
    );
}

fn make_directory_alias(fixture: &Fixture, name: &str, referent: &str) {
    let home = fixture.root.join("home");
    let alias = home.join(name);
    #[cfg(unix)]
    std::os::unix::fs::symlink(referent, alias).unwrap();
    #[cfg(windows)]
    {
        let mut command = Command::new("powershell.exe");
        command.args(["-NoProfile", "-NonInteractive", "-Command",
            "New-Item -ErrorAction Stop -ItemType Junction -Path $env:LOADOUT_JUNCTION -Target $env:LOADOUT_REFERENT | Out-Null"])
            .env("LOADOUT_JUNCTION", alias)
            .env("LOADOUT_REFERENT", home.join(referent));
        let output = child::run(command, &fixture.root);
        assert!(output.status.success(), "{}", text(&output));
    }
}

#[test]
fn update_keeps_unrelated_targets_lexical() {
    let fixture = fixture();
    fs::write(fixture.root.join("portable/store/file"), "original").unwrap();
    fs::create_dir(fixture.root.join("home/required")).unwrap();
    let mut job = job(&fixture, "effect");
    job["depends_on"] = json!(["file"]);
    let mut tasks = json!({
        "file": file("file", "copy", "file", "~/required/prerequisite"),
        "job": job,
    });
    profile(&fixture, tasks.clone());
    run(&fixture, "apply", &["--allow-observe", "--yes"], 0);
    let original = state(&fixture);

    fs::create_dir(fixture.root.join("home/other")).unwrap();
    make_directory_alias(&fixture, "alias", "other");
    tasks["unrelated"] = file("file", "link", "file", "~/alias/ignored");
    tasks["job"]["properties"]["update"] = updater(
        &fixture,
        ("printf updated > updates", &["write", "updates", "updated"]),
    );
    profile(&fixture, tasks.clone());

    let before = fixture.snapshot();
    update(&fixture, &["--dry-run", "--allow-observe"], 0);
    assert_eq!(fixture.snapshot(), before);
    update(&fixture, &["--yes", "--allow-observe"], 0);
    assert_eq!(state(&fixture), original);
    assert_eq!(
        fs::read(fixture.root.join("home/updates")).unwrap(),
        b"updated"
    );
    assert!(!fixture.root.join("home/other/ignored").exists());

    let mut conflict = tasks.clone();
    conflict["unrelated"]["properties"]["target"] = json!("~/required/prerequisite/child");
    profile(&fixture, conflict);
    let before = fixture.snapshot();
    let blocked = text(&update(&fixture, &["--yes", "--allow-observe"], 2));
    assert_contains(&blocked, &["Overlap"]);
    assert_eq!(fixture.snapshot(), before);

    // The required copy's own Target still needs a safe no-follow match.
    profile(&fixture, tasks);
    fs::rename(
        fixture.root.join("home/required"),
        fixture.root.join("home/moved"),
    )
    .unwrap();
    make_directory_alias(&fixture, "required", "moved");
    let before = fixture.snapshot();
    let blocked = text(&update(&fixture, &["--yes", "--allow-observe"], 2));
    assert_contains(&blocked, &["Unavailable"]);
    assert_eq!(fixture.snapshot(), before);
}
