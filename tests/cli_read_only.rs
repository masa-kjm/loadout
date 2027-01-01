//! v0.2 binary acceptance in disposable machine, configuration, source and state trees.
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::atomic::{AtomicU64, Ordering},
};

use std::{
    io::{BufRead, BufReader, Write},
    process::{Child, ChildStdin, Stdio},
    sync::mpsc,
    thread,
    time::Duration,
};

#[path = "support/child.rs"]
mod child;

#[path = "../src/schema_generation.rs"]
mod schema_generation;
use schema_generation::CURRENT_MANAGED_GENERATION;

const FORMAT_VERSION: u32 = 4;

static NEXT: AtomicU64 = AtomicU64::new(0);

#[cfg(windows)]
fn normal_existing_path(path: PathBuf) -> PathBuf {
    let canonical = fs::canonicalize(path).unwrap();
    let raw = canonical.to_str().unwrap();
    if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{unc}"))
    } else {
        PathBuf::from(raw.strip_prefix(r"\\?\").unwrap_or(raw))
    }
}

#[cfg(not(windows))]
fn normal_existing_path(path: PathBuf) -> PathBuf {
    fs::canonicalize(path).unwrap()
}

struct Fixture {
    root: PathBuf,
    binary: PathBuf,
}
impl Fixture {
    fn new() -> Self {
        Self::with_binary(Path::new(env!("CARGO_BIN_EXE_loadout")))
    }

    fn with_binary(binary: &Path) -> Self {
        let root = std::env::temp_dir().join(format!(
            "loadout-cli-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        let root = normal_existing_path(root);
        let fixture = Self {
            root,
            binary: binary.to_owned(),
        };
        for dir in [
            "home",
            "config/loadout",
            "portable/profiles",
            "store",
            "cwd",
            "state",
        ] {
            fs::create_dir_all(fixture.path(dir)).unwrap();
        }
        fixture.write("store/source", "content\n");
        fixture.environment(Some("base"));
        fixture.profile("base", "item", "~/target");
        fixture
    }
    fn path(&self, name: &str) -> PathBuf {
        self.root.join(name).components().collect()
    }
    fn write(&self, name: &str, text: &str) {
        let path = self.path(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
    fn write_current_profile(&self, path: &str, body: &str) {
        self.write(
            path,
            &format!("schema_version: {CURRENT_MANAGED_GENERATION}\n{body}"),
        );
    }
    fn environment(&self, default: Option<&str>) {
        let default = default
            .map(|id| format!("default_profile: {id}\n"))
            .unwrap_or_default();
        self.write("portable/config.yaml", &format!("schema_version: 2\n{default}profile_discovery:\n  paths: [profiles]\nstores:\n  files:\n    type: local\n    properties:\n      path: ../store\n"));
    }
    fn profile(&self, id: &str, resource: &str, target: &str) {
        self.write_current_profile(&format!("portable/profiles/{id}.yaml"), &format!("id: {id}\nresources:\n  {resource}:\n    type: file\n    properties:\n      kind: file\n      operation: link\n      source:\n        store: files\n        path: source\n      target: {target}\n"));
    }
    fn command(&self) -> Command {
        self.command_with_home(&self.path("home"))
    }
    fn command_with_home(&self, home: &Path) -> Command {
        let mut command = Command::new(&self.binary);
        command.current_dir(self.path("cwd"));
        // Keep platform process-launch essentials while overriding every application location.
        command
            .env("HOME", home)
            .env("USERPROFILE", home)
            .env("XDG_CONFIG_HOME", self.path("config"))
            .env("XDG_STATE_HOME", self.path("state"))
            .env("APPDATA", self.path("config"))
            .env("LOCALAPPDATA", self.path("state"));
        command
    }
    fn run(&self, args: &[&str]) -> Output {
        let before = self.snapshot();
        let mut command = self.command();
        command.args(args);
        let output = child::run(command, &self.root);
        assert_eq!(
            self.snapshot(),
            before,
            "read-only invocation changed a fixture: {args:?}"
        );
        output
    }
    fn snapshot(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        fn visit(path: &Path, output: &mut BTreeMap<PathBuf, Vec<u8>>) {
            let meta = fs::symlink_metadata(path).unwrap();
            if meta.file_type().is_symlink() {
                output.insert(
                    path.to_owned(),
                    format!("link:{:?}", fs::read_link(path).unwrap()).into_bytes(),
                );
            } else if meta.is_dir() {
                output.insert(path.to_owned(), b"directory".to_vec());
                for entry in fs::read_dir(path).unwrap() {
                    visit(&entry.unwrap().path(), output);
                }
            } else {
                output.insert(path.to_owned(), fs::read(path).unwrap());
            }
        }
        let mut output = BTreeMap::new();
        visit(&self.root, &mut output);
        output
    }
    fn state(&self, resources: Value, active: Value) {
        let active = match active {
            Value::Object(mut operation) => {
                let schedule = operation
                    .get("actions")
                    .and_then(Value::as_object)
                    .map(|actions| actions.keys().cloned().collect::<Vec<_>>())
                    .unwrap_or_default();
                let graph_actions = operation
                    .get("actions")
                    .and_then(Value::as_object)
                    .map(|actions| {
                        actions
                            .iter()
                            .map(|(id, action)| {
                                let role = match action["kind"].as_str().unwrap() {
                                    "create_link" | "create_copy" | "create_directory_link" => {
                                        "current_create"
                                    }
                                    "replace_link"
                                    | "relocate_link"
                                    | "replace_copy"
                                    | "relocate_copy"
                                    | "replace_directory_link"
                                    | "relocate_directory_link" => "current_change",
                                    "replace_ownership" | "replace_effect" => "current_handoff",
                                    "remove_link" | "remove_copy" | "remove_directory_link" => {
                                        "stale_remove"
                                    }
                                    "forget_missing" => "forget_missing",
                                    kind => panic!("unsupported fixture action kind {kind}"),
                                };
                                json!({
                                    "id": id,
                                    "resource_id": action["resource_id"],
                                    "role": role,
                                    "topology_authority": { "current": [], "historical": [] },
                                    "topology_delta": { "add_current_direct": [], "remove_current_direct": [], "add_historical_direct": [], "remove_historical_direct": [], "add_current_barriers": [], "remove_current_barriers": [], "add_historical_barriers": [], "remove_historical_barriers": [], "advance_current_barriers": [], "advance_historical_barriers": [], "replace_current_barriers": [], "replace_historical_barriers": [] },
                                })
                            })
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                if CURRENT_MANAGED_GENERATION >= 8 {
                    operation.insert(
                        "schema_version".to_owned(),
                        json!(CURRENT_MANAGED_GENERATION),
                    );
                }
                operation.insert("schedule".to_owned(), json!(schedule));
                operation.insert("skip_reasons".to_owned(), json!({}));
                operation.insert(
                    "graph".to_owned(),
                    json!({
                        "actions": graph_actions,
                        "direct_edges": [],
                        "barriers": [],
                        "schedule": schedule,
                        "stale_topology_snapshot": { "current": [], "historical": [] },
                    }),
                );
                Value::Object(operation)
            }
            active => active,
        };
        self.write_state(u64::from(CURRENT_MANAGED_GENERATION), resources, active);
    }

    fn write_state(&self, generation: u64, resources: Value, active: Value) {
        self.write(
            "state/loadout/state.json",
            &json!({"schema_version": generation,"resources":resources,"applied_lifecycle_topology":{"current":[],"historical":[]},"active_operation":active,"manual_resolutions":[]})
                .to_string(),
        );
    }
    fn known(&self, target: &str) -> Value {
        let source = self.path("store/source");
        let target = self.path(&format!("home/{target}"));
        let definition = json!({"format":"loadout.resolved-file-link.v1","kind":"file","operation":"link","source_path":source,"target_path":target,"type":"file"});
        let digest = Sha256::digest(serde_json_canonicalizer::to_vec(&definition).unwrap());
        json!({"definition_hash":format!("sha256:{digest:x}"),"effect":{"kind":"file_link","source_path":source,"target_path":target,"link_target":source}})
    }
    fn known_copy(&self, target: &str, contents: &[u8]) -> Value {
        let source = self.path("store/source");
        let target = self.path(&format!("home/{target}"));
        let definition = json!({"format":"loadout.resolved-file-copy.v1","kind":"file","operation":"copy","source_path":source,"target_path":target,"type":"file"});
        let definition_digest =
            Sha256::digest(serde_json_canonicalizer::to_vec(&definition).unwrap());
        let content_digest = Sha256::digest(contents);
        json!({"definition_hash":format!("sha256:{definition_digest:x}"),"effect":{"kind":"file_copy","source_path":source,"target_path":target,"content_fingerprint":format!("sha256:{content_digest:x}")}})
    }
    fn known_directory_link(&self, source: &str, target: &str) -> Value {
        let source = self.path(source);
        let target = self.path(&format!("home/{target}"));
        let definition = json!({"format":"loadout.resolved-directory-link.v1","kind":"directory","operation":"link","source_path":source,"target_path":target,"type":"file"});
        let digest = Sha256::digest(serde_json_canonicalizer::to_vec(&definition).unwrap());
        json!({"definition_hash":format!("sha256:{digest:x}"),"effect":{"kind":"directory_link","source_path":source,"target_path":target,"link_target":source}})
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}
fn state(fixture: &Fixture) -> Value {
    serde_json::from_slice(&fs::read(fixture.path("state/loadout/state.json")).unwrap()).unwrap()
}
fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}
fn expect(output: Output, code: i32, needles: &[&str]) {
    assert_eq!(output.status.code(), Some(code), "{}", text(&output));
    let text = text(&output);
    for needle in needles {
        assert!(text.contains(needle), "missing {needle:?} in {text}");
    }
}

fn json_report(output: Output, code: i32) -> Value {
    assert_eq!(output.status.code(), Some(code), "{}", text(&output));
    assert!(output.stdout.ends_with(b"\n"), "{}", text(&output));
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["format_version"], FORMAT_VERSION, "{report}");
    report
}

fn observation<'a>(report: &'a Value, resource_id: &str) -> &'a Value {
    let resource = report["resources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|resource| resource["resource_id"] == resource_id)
        .unwrap_or_else(|| panic!("missing resource {resource_id:?} in {report}"));
    let observations = resource["observations"].as_array().unwrap();
    assert_eq!(observations.len(), 1, "{resource}");
    assert_eq!(observations[0]["resource_id"], resource_id);
    &observations[0]
}

fn active_link_operation(fixture: &Fixture) -> Value {
    json!({
        "id": "interrupted-operation",
        "desired_hash": format!("sha256:{}", "a".repeat(64)),
        "actions": {
            "a1": {
                "kind": "create_link",
                "resource_id": "base/pending",
                "target_path": fixture.path("home/pending"),
                "precondition": {"target": "missing"},
                "postcondition": {
                    "target": "expected_link",
                    "link_target": fixture.path("store/source"),
                },
                "status": "pending",
            },
        },
    })
}

fn assert_active_link_operation(fixture: &Fixture, report: &Value) {
    assert_eq!(
        report["active_operation"],
        json!({
            "operation_id": "interrupted-operation",
            "actions": [{
                "action_id": "a1",
                "resource_id": "base/pending",
                "kind": "create_link",
                "status": "pending",
                "target_path": {"display": fixture.path("home/pending").display().to_string()},
            }],
        }),
    );
}

fn assert_unavailable_diff(fixture: &Fixture, report: &Value, reason: &str, target: &Path) {
    let unavailable = observation(report, "base/unavailable");
    assert_eq!(unavailable["comparison"], "known_to_actual");
    assert_eq!(unavailable["kind"], "file_link");
    assert_eq!(
        unavailable["target_path"],
        json!({"display": target.display().to_string()}),
    );
    assert_eq!(unavailable["result"]["status"], "unavailable");
    assert_eq!(unavailable["result"]["reason"], reason);
    assert_active_link_operation(fixture, report);
}

/// A separate process that owns the same operating-system lock used by the state repository.
struct StateLockWitness {
    child: Child,
    input: ChildStdin,
}

impl StateLockWitness {
    fn hold(path: &Path) -> Self {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "state_lock_witness_helper", "--nocapture"])
            .env("LOADOUT_STATE_LOCK_WITNESS", path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let input = child.stdin.take().unwrap();
        let output = BufReader::new(child.stdout.take().unwrap());
        let witness = Self { child, input };
        let (signal, held) = mpsc::channel();
        thread::spawn(move || {
            if output
                .lines()
                .map_while(Result::ok)
                .any(|line| line == "held")
            {
                let _ = signal.send(());
            }
        });
        held.recv_timeout(Duration::from_secs(20))
            .expect("state lock witness did not signal acquisition");
        witness
    }

    fn release(&mut self) {
        self.input.write_all(b"exit\n").unwrap();
        self.input.flush().unwrap();
        assert!(self.child.wait().unwrap().success());
    }
}

/// The helper runs in a separate test process so its operating-system lock contends with the CLI process.
#[test]
fn state_lock_witness_helper() {
    let Some(path) = std::env::var_os("LOADOUT_STATE_LOCK_WITNESS") else {
        return;
    };
    let path = PathBuf::from(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .unwrap();
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;

        // The descriptor stays open and owned by this process.
        let result = unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        assert_eq!(result, 0, "{}", std::io::Error::last_os_error());
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, LockFileEx,
        };
        use windows_sys::Win32::System::IO::OVERLAPPED;

        let mut overlapped = OVERLAPPED::default();
        // The handle stays open and the synchronous call uses the zero offset in OVERLAPPED.
        let result = unsafe {
            LockFileEx(
                lock.as_raw_handle(),
                LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
                0,
                u32::MAX,
                u32::MAX,
                &mut overlapped,
            )
        };
        assert_ne!(result, 0, "{}", std::io::Error::last_os_error());
    }
    // In serial mode libtest may leave its test name on a partial output line.
    let mut stdout = std::io::stdout().lock();
    writeln!(stdout, "\nheld").unwrap();
    stdout.flush().unwrap();
    let mut command = String::new();
    std::io::stdin().lock().read_line(&mut command).unwrap();
    assert_eq!(command.trim_end(), "exit");
    // Skip destructors so the operating system releases the lock on process exit.
    std::process::exit(0);
}

impl Drop for StateLockWitness {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

#[test]
fn explicit_configuration_precedes_invalid_runtime_and_positional_root_precedes_default() {
    let f = Fixture::new();
    f.write("config/loadout/loadout.yaml", "invalid");
    f.profile("work", "work-item", "~/work-target");
    expect(
        f.run(&["validate", "--config", "../portable/config.yaml"]),
        0,
        &["base"],
    );
    expect(
        f.run(&["plan", "work", "--config", "../portable/config.yaml"]),
        0,
        &[
            "executable",
            "create_link",
            "work/work-item",
            "work-target",
            "target missing",
        ],
    );
    assert!(!f.path("state/loadout").exists());
    f.profile("work", "work-item", "~/missing/target");
    expect(
        f.run(&["validate", "work", "--config", "../portable/config.yaml"]),
        0,
        &["work"],
    );
}

#[test]
fn runtime_selection_and_default_config_fallback_resolve_their_own_bases() {
    let f = Fixture::new();
    f.write(
        "config/loadout/loadout.yaml",
        "schema_version: 1\nconfig_path: ../../portable/config.yaml\n",
    );
    expect(f.run(&["plan"]), 0, &["base/item", "create_link"]);
    f.write(
        "config/loadout/loadout.yaml",
        "schema_version: 1\nconfig_path: ~/../portable/config.yaml\n",
    );
    expect(f.run(&["validate"]), 0, &["base"]);
    // Default config files have their own relative store/discovery bases.
    let environment = "schema_version: 2\ndefault_profile: base\nprofile_discovery:\n  paths: [../../portable/profiles]\nstores:\n  files:\n    type: local\n    properties:\n      path: ../../store\n";
    f.write("config/loadout/config.yaml", environment);
    f.write("config/loadout/loadout.yaml", "schema_version: 1\n");
    expect(f.run(&["validate"]), 0, &["base"]);
    fs::remove_file(f.path("config/loadout/loadout.yaml")).unwrap();
    expect(f.run(&["plan"]), 0, &["executable"]);
    let absolute = f.path("portable/config.yaml");
    expect(
        f.run(&["validate", "--config", absolute.to_str().unwrap()]),
        0,
        &["base"],
    );
}

#[test]
fn relative_configuration_selection_preserves_dot_prefixed_entries() {
    let f = Fixture::new();
    let cwd_entry = "cwd/.loadout/.config.yaml";
    let runtime_entry = "config/loadout/.loadout/.config.yaml";
    let home_entry = "home/.loadout/.config.yaml";
    for entry in [cwd_entry, runtime_entry, home_entry] {
        f.write(entry, "");
    }
    f.write(
        "config/loadout/loadout.yaml",
        "schema_version: 1\nconfig_path: ./.loadout/./.config.yaml\n",
    );

    let mut cases = vec![
        (vec!["config", "path"], runtime_entry),
        (
            vec!["config", "path", "--config", "./.loadout/./.config.yaml"],
            cwd_entry,
        ),
        (
            vec!["config", "path", "--config", "~/./.loadout/.config.yaml"],
            home_entry,
        ),
    ];
    if cfg!(windows) {
        cases.push((
            vec!["config", "path", "--config", r".\.loadout\.\.config.yaml"],
            cwd_entry,
        ));
    }
    for (args, entry) in cases {
        let output = f.run(&args);
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            String::from_utf8(output.stdout).unwrap().trim_end(),
            f.path(entry).to_str().unwrap(),
        );
    }
}

#[test]
fn selected_root_validation_and_argument_rejections() {
    let f = Fixture::new();
    f.environment(None);
    for command in ["validate", "plan"] {
        expect(
            f.run(&[command, "--config", "../portable/config.yaml"]),
            2,
            &["profile"],
        );
        expect(
            f.run(&[command, "--config", "../portable/config.yaml", "base"]),
            0,
            &["base"],
        );
    }
    f.profile("work", "item", "~/another");
    expect(
        f.run(&["validate", "--config", "../portable/config.yaml", "work"]),
        0,
        &["work"],
    );
    f.write_current_profile(
        "portable/profiles/work.yaml",
        "id: work\nincludes: [{id: missing}]\nresources: {}\n",
    );
    expect(
        f.run(&["validate", "--config", "../portable/config.yaml", "work"]),
        2,
        &["missing"],
    );
    expect(
        f.run(&["validate", "--config", "../portable/config.yaml", "base"]),
        0,
        &["valid profile: base"],
    );
    for args in [
        vec!["validate", "--all"],
        vec!["validate", "--all", "base"],
        vec!["plan", "base", "work"],
        vec!["validate", "base", "work"],
        vec!["plan", "--all"],
        vec!["validate", "--profile", "base"],
        vec!["plan", "--profile", "base"],
        vec!["diff", "--config", "bad"],
        vec!["diff", "base"],
        vec!["diff", "--all"],
        vec!["validate", "--config"],
        vec!["plan", "--yes"],
        vec!["plan", "--dry-run"],
    ] {
        expect(f.run(&args), 2, &["input error"]);
    }
}

#[test]
fn selected_root_reports_phase_and_dependency_provenance_without_mutation() {
    let f = Fixture::new();
    f.write_current_profile(
        "portable/profiles/child.yaml",
        "id: child\nresources:\n  item:\n    type: file\n    properties:\n      kind: file\n      operation: link\n      source: {store: files, path: source}\n      target: ~/child-target\n",
    );
    f.write_current_profile(
        "portable/profiles/base.yaml",
        "id: base\nstages:\n  early: {after: []}\n  late: {after: [early]}\nincludes: [{id: child, as: child, stage: early}]\nresource_dependencies:\n  - {before: child/item, after: item}\nresources:\n  item:\n    type: file\n    stage: late\n    properties:\n      kind: file\n      operation: link\n      source: {store: files, path: source}\n      target: ~/target\n",
    );
    let config = "../portable/config.yaml";
    let validate = f.run(&["validate", "--config", config]);
    expect(
        validate,
        0,
        &["valid profile: base", "checked closure: base, base/child"],
    );
    let plan = f.run(&["plan", "--config", config]);
    let explicit = f.run(&["plan", "--config", config, "--format", "text"]);
    assert_eq!(plan.stdout, explicit.stdout);
    assert_eq!(plan.stderr, explicit.stderr);
    expect(
        plan,
        0,
        &[
            "create_link base/item",
            "target missing",
            "Planned actions: 2. Already satisfied: 0.",
        ],
    );
    let json = successful_json_report(f.run(&["plan", "--config", config, "--format", "json"]));
    assert_eq!(json["format_version"], FORMAT_VERSION);
    assert_eq!(json["profile_id"], "base");
    assert_eq!(json["executable"], true);
    assert_eq!(json["diagnostics"], json!([]));
    assert_eq!(json["task_observations"], json!([]));
    assert_eq!(
        json["phases"],
        json!([
            {"phase_id": "stage/base/early", "after": []},
            {"phase_id": "stage/base/late", "after": ["stage/base/early"]},
        ])
    );
    assert_eq!(
        json["actions"],
        json!([
            {"resource_id": "base/child/item", "kind": "create_link", "reason": "target_missing", "target_paths": [{"display": f.path("home/child-target").display().to_string()}]},
            {"resource_id": "base/item", "kind": "create_link", "reason": "target_missing", "target_paths": [{"display": f.path("home/target").display().to_string()}]},
        ])
    );
    assert_eq!(json["resources"][1]["resource_id"], "base/item");
    assert_eq!(json["resources"][1]["phase"]["phase_id"], "stage/base/late");
    assert_eq!(
        json["resources"][1]["depends_on"][0]["resource_id"],
        "base/child/item"
    );
    assert!(
        json["resources"][1]["depends_on"][0]["source"]
            .as_str()
            .unwrap()
            .contains("field=resource_dependencies")
    );
    for args in [
        vec!["resource", "list", "--config", config],
        vec!["plan", "--config", config, "--verbose"],
        vec!["apply", "--config", config, "--dry-run", "--verbose"],
    ] {
        let output = f.run(&args);
        expect(
            output,
            0,
            &[
                "stage/base/late",
                "stage/base/early",
                "base/child/item -> base/item",
                "profile=base",
                "include_path=base/child; field=includes.stage",
                "field=resource_dependencies",
            ],
        );
    }
    expect(
        f.run(&["resource", "show", "--config", config, "base/item"]),
        0,
        &[
            "stage/base/late",
            "base/child/item -> base/item",
            "profile=base",
        ],
    );
}

#[cfg(any(unix, windows))]
fn ownership_handoff_root(
    fixture: &Fixture,
    runtime: &str,
    editor: &str,
    editor_after: &str,
    extra: &str,
) {
    let alias = |profile, instance| {
        if profile == instance {
            String::new()
        } else {
            format!(", as: {instance}")
        }
    };
    let runtime_alias = alias("mise", runtime);
    let editor_alias = alias("neovim", editor);
    fixture.write_current_profile(
        "portable/profiles/base.yaml",
        &format!(
            "id: base\nstages:\n  runtime-manager: {{after: []}}\n  editor: {{after: [{editor_after}]}}\nincludes:\n  - {{id: mise{runtime_alias}, stage: runtime-manager}}\n  - {{id: neovim{editor_alias}, stage: editor}}\n{extra}"
        ),
    );
}

#[cfg(any(unix, windows))]
fn ownership_handoff_profiles(fixture: &Fixture) {
    fixture.profile("mise", "tools", "~/mise");
    fixture.write("store/nvim/config", "nvim content");
    fixture.write_current_profile(
        "portable/profiles/neovim.yaml",
        "id: neovim\nresources:\n  nvim:\n    type: file\n    properties:\n      kind: directory\n      operation: link\n      source: {store: files, path: nvim}\n      target: ~/nvim\n",
    );
}

#[cfg(any(unix, windows))]
#[test]
fn staged_alias_ownership_handoff_preserves_order_and_link_entries() {
    verify_staged_alias_ownership_handoff("runtime-manager");
}

#[cfg(any(unix, windows))]
#[test]
fn staged_alias_ownership_handoff_preserves_a_recorded_only_predecessor() {
    verify_staged_alias_ownership_handoff("");
}

#[cfg(any(unix, windows))]
fn verify_staged_alias_ownership_handoff(declared_predecessor: &str) {
    let fixture = Fixture::new();
    let config = "../portable/config.yaml";
    ownership_handoff_profiles(&fixture);
    ownership_handoff_root(
        &fixture,
        "mise",
        "neovim",
        "runtime-manager",
        "resources: {}\n",
    );
    expect(
        fixture
            .command()
            .args(["apply", "--config", config, "--yes"])
            .output()
            .unwrap(),
        0,
        &["apply completed: 2 committed actions"],
    );

    let topology = |runtime, editor| {
        json!({
            "current": [
                {"id":"stage/base/editor","after":["stage/base/runtime-manager"],"members":[editor],"origin":"stage"},
                {"id":"stage/base/runtime-manager","after":[],"members":[runtime],"origin":"stage"},
            ],
            "historical": []
        })
    };
    let old_state = state(&fixture);
    assert_eq!(
        old_state["applied_lifecycle_topology"],
        topology("base/mise/tools", "base/neovim/nvim")
    );
    let targets = [fixture.path("home/mise"), fixture.path("home/nvim")];
    let before_links = targets.each_ref().map(|path| fs::read_link(path).unwrap());
    #[cfg(unix)]
    let entry_id = |path: &Path| {
        use std::os::unix::fs::MetadataExt as _;
        let meta = fs::symlink_metadata(path).unwrap();
        (meta.dev(), meta.ino())
    };
    #[cfg(unix)]
    let before_entries = targets.each_ref().map(|path| entry_id(path));

    ownership_handoff_root(
        &fixture,
        "z-mise-config",
        "neovim-config",
        declared_predecessor,
        "resources: {}\n",
    );
    let args = ["plan", "--config", config, "--format", "json"];
    let plan = json_report(fixture.run(&args), 0);
    assert_eq!(plan["executable"], true, "{plan}");
    let actions = plan["actions"].as_array().unwrap();
    assert_eq!(actions.len(), 2, "{plan}");
    for (action, old, new) in [
        (&actions[0], "base/mise/tools", "base/z-mise-config/tools"),
        (&actions[1], "base/neovim/nvim", "base/neovim-config/nvim"),
    ] {
        assert_eq!(action["kind"], "replace_ownership", "{action}");
        assert_eq!(action["resource_id"], new, "{action}");
        assert_eq!(action["replaced_resource_id"], old, "{action}");
    }

    let before_apply = fixture.snapshot();
    expect(
        fixture
            .command()
            .args(["apply", "--config", config, "--yes"])
            .output()
            .unwrap(),
        0,
        &["apply completed: 2 committed actions"],
    );
    let final_state = state(&fixture);
    assert_eq!(
        final_state["applied_lifecycle_topology"],
        topology("base/z-mise-config/tools", "base/neovim-config/nvim")
    );
    assert_eq!(
        final_state["resources"],
        json!({
            "base/z-mise-config/tools": old_state["resources"]["base/mise/tools"],
            "base/neovim-config/nvim": old_state["resources"]["base/neovim/nvim"],
        })
    );
    assert!(final_state["active_operation"].is_null());
    assert_eq!(
        targets.each_ref().map(|path| fs::read_link(path).unwrap()),
        before_links
    );
    #[cfg(unix)]
    assert_eq!(
        targets.each_ref().map(|path| entry_id(path)),
        before_entries
    );
    let unchanged_paths = |mut snapshot: BTreeMap<PathBuf, Vec<u8>>| {
        snapshot.retain(|path, _| !path.starts_with(fixture.path("state")));
        snapshot
    };
    assert_eq!(
        unchanged_paths(fixture.snapshot()),
        unchanged_paths(before_apply)
    );
    let next = json_report(fixture.run(&args), 0);
    assert_eq!(next["executable"], true);
    assert!(
        next["actions"]
            .as_array()
            .unwrap()
            .iter()
            .all(|action| action["kind"] == "noop"),
        "{next}"
    );
}

#[cfg(any(unix, windows))]
#[test]
fn ownership_handoff_preserves_other_members_of_a_historical_barrier() {
    let fixture = Fixture::new();
    let config = "../portable/config.yaml";
    ownership_handoff_profiles(&fixture);
    let write_profile = |alias| {
        fixture.write_current_profile(
            "portable/profiles/base.yaml",
            &format!(
                "id: base\nstages: {{managed: {{after: []}}}}\nincludes: [{{id: mise, as: {alias}, stage: managed}}, {{id: neovim, stage: managed}}]\nresources: {{}}\n"
            ),
        );
    };
    write_profile("mise");
    let apply = || {
        fixture
            .command()
            .args(["apply", "--config", config, "--yes"])
            .output()
            .unwrap()
    };
    expect(apply(), 0, &["apply completed: 2 committed actions"]);
    let mut old_state = state(&fixture);
    let mut barrier = old_state["applied_lifecycle_topology"]["current"][0].clone();
    assert_eq!(
        barrier["members"],
        json!(["base/mise/tools", "base/neovim/nvim"])
    );
    old_state["applied_lifecycle_topology"] =
        json!({"current": [], "historical": [barrier.clone()]});
    fixture.write("state/loadout/state.json", &old_state.to_string());

    write_profile("mise-config");
    expect(apply(), 0, &["apply completed: 1 committed actions"]);
    let final_state = state(&fixture);
    barrier["members"] = json!(["base/mise-config/tools", "base/neovim/nvim"]);
    assert_eq!(
        final_state["applied_lifecycle_topology"],
        json!({"current": [], "historical": [barrier]})
    );
    assert_eq!(
        final_state["resources"],
        json!({
            "base/mise-config/tools": old_state["resources"]["base/mise/tools"],
            "base/neovim/nvim": old_state["resources"]["base/neovim/nvim"],
        })
    );
    assert!(final_state["active_operation"].is_null());
}

#[cfg(any(unix, windows))]
#[test]
fn ownership_handoff_with_incident_direct_dependency_blocks_the_whole_plan() {
    let fixture = Fixture::new();
    let config = "../portable/config.yaml";
    let old = "base/mise/tools";
    let new = "base/mise-config/tools";
    let dependent = "base/neovim/nvim";
    ownership_handoff_profiles(&fixture);
    ownership_handoff_root(
        &fixture,
        "mise",
        "neovim",
        "runtime-manager",
        "resource_dependencies: [{before: mise/tools, after: neovim/nvim}]\nresources: {}\n",
    );
    expect(
        fixture
            .command()
            .args(["apply", "--config", config, "--yes"])
            .output()
            .unwrap(),
        0,
        &["apply completed: 2 committed actions"],
    );
    assert!(
        state(&fixture)["applied_lifecycle_topology"]["current"]
            .as_array()
            .unwrap()
            .contains(&json!({"from":old,"to":dependent,"origin":"depends_on"}))
    );
    ownership_handoff_root(
        &fixture,
        "mise-config",
        "neovim",
        "runtime-manager",
        "resources:\n  independent:\n    type: file\n    properties:\n      kind: file\n      operation: link\n      source: {store: files, path: source}\n      target: ~/independent\n",
    );
    expect(
        fixture.run(&["plan", "--config", config]),
        2,
        &[old, new, dependent],
    );
    let plan = json_report(
        fixture.run(&["plan", "--config", config, "--format", "json"]),
        2,
    );
    assert_eq!(plan["executable"], false);
    assert_eq!(plan["actions"], json!([]));
    let diagnostic = plan["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .find(|diagnostic| diagnostic["kind"] == "identity_handoff_topology")
        .unwrap_or_else(|| panic!("missing handoff topology diagnostic in {plan}"));
    assert_eq!(diagnostic["old_resource_id"], old, "{diagnostic}");
    assert_eq!(diagnostic["new_resource_id"], new, "{diagnostic}");
    assert!(diagnostic["fact"].as_str().unwrap().contains(dependent));
    expect(
        fixture.run(&["apply", "--config", config, "--dry-run"]),
        2,
        &[old, new, dependent],
    );
    let before_apply = fixture.snapshot();
    let output = fixture
        .command()
        .args(["apply", "--config", config, "--yes"])
        .output()
        .unwrap();
    expect(output, 2, &[old, new, dependent]);
    assert_eq!(fixture.snapshot(), before_apply);
    assert!(state(&fixture)["active_operation"].is_null());

    // Removing the dependent later would withdraw the edge after the handoff's commit.
    fixture.write_current_profile(
        "portable/profiles/base.yaml",
        "id: base\nstages:\n  runtime-manager: {after: []}\n  editor: {after: [runtime-manager]}\nincludes:\n  - {id: mise, as: mise-config, stage: runtime-manager}\nresources: {}\n",
    );
    let before_apply = fixture.snapshot();
    expect(
        fixture
            .command()
            .args(["apply", "--config", config, "--yes"])
            .output()
            .unwrap(),
        2,
        &[old, new, dependent],
    );
    assert_eq!(fixture.snapshot(), before_apply);
}

#[cfg(any(unix, windows))]
#[test]
fn ownership_handoff_reverse_order_reports_desired_ids_to_rebuild() {
    let fixture = Fixture::new();
    let config = "../portable/config.yaml";
    ownership_handoff_profiles(&fixture);
    ownership_handoff_root(
        &fixture,
        "mise",
        "neovim",
        "runtime-manager",
        "resources: {}\n",
    );
    let apply = || {
        fixture
            .command()
            .args(["apply", "--config", config, "--yes"])
            .output()
            .unwrap()
    };
    expect(apply(), 0, &["apply completed: 2 committed actions"]);

    let reversed_stages =
        "id: base\nstages:\n  runtime-manager: {after: [editor]}\n  editor: {after: []}\n";
    let profile = "portable/profiles/base.yaml";
    let reversed = format!(
        "{reversed_stages}includes:\n  - {{id: mise, as: mise-config, stage: runtime-manager}}\n  - {{id: neovim, as: neovim-config, stage: editor}}\nresources: {{}}\n"
    );
    fixture.write_current_profile(profile, &reversed);
    expect(
        fixture.run(&["plan", "--config", config]),
        2,
        &[
            "recorded order base/mise/tools -> base/neovim/nvim",
            "proposed order base/neovim-config/nvim -> base/mise-config/tools",
            "remove these resources from Desired temporarily",
            "base/mise/tools -> base/mise-config/tools",
            "base/neovim/nvim -> base/neovim-config/nvim",
        ],
    );
    let plan = json_report(
        fixture.run(&["plan", "--config", config, "--format", "json"]),
        2,
    );
    assert_eq!(plan["actions"], json!([]));
    let diagnostic = plan["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .find(|diagnostic| diagnostic["kind"] == "recorded_order_conflict")
        .unwrap();
    assert_eq!(
        diagnostic["rebuild_set"],
        json!(["base/mise/tools", "base/neovim/nvim"])
    );
    assert_eq!(
        diagnostic["rebuild_desired"],
        json!([
            {"recorded_resource_id": "base/mise/tools", "desired_resource_id": "base/mise-config/tools"},
            {"recorded_resource_id": "base/neovim/nvim", "desired_resource_id": "base/neovim-config/nvim"},
        ])
    );

    fixture.write_current_profile(profile, &format!("{reversed_stages}resources: {{}}\n"));
    expect(apply(), 0, &["apply completed: 2 committed actions"]);
    assert_eq!(state(&fixture)["resources"], json!({}));
    assert_eq!(
        state(&fixture)["applied_lifecycle_topology"]["current"],
        json!([])
    );
    fixture.write_current_profile(profile, &reversed);
    let plan = json_report(
        fixture.run(&["plan", "--config", config, "--format", "json"]),
        0,
    );
    let actions = plan["actions"].as_array().unwrap();
    assert_eq!(actions[0]["resource_id"], "base/neovim-config/nvim");
    assert_eq!(actions[1]["resource_id"], "base/mise-config/tools");
    expect(apply(), 0, &["apply completed: 2 committed actions"]);
}

#[cfg(any(unix, windows))]
#[test]
fn legacy_ownership_handoff_reports_conflicting_known_before_recovery() {
    let fixture = Fixture::new();
    let config = "../portable/config.yaml";
    let old = "base/item";
    let new = "base/renamed";
    let apply = || {
        fixture
            .command()
            .args(["apply", "--config", config, "--yes"])
            .output()
            .unwrap()
    };
    expect(apply(), 0, &["apply completed: 1 committed actions"]);
    fixture.profile("base", "renamed", "~/target");

    let predicate = json!({"target": "expected_link", "link_target": fixture.path("store/source")});
    fixture.state(
        json!({old: fixture.known("target")}),
        json!({
            "id": "legacy-operation",
            "desired_hash": format!("sha256:{}", "a".repeat(64)),
            "actions": {
                "a1": {
                    "kind": "replace_ownership",
                    "resource_id": new,
                    "old_resource_id": old,
                    "target_path": fixture.path("home/target"),
                    "precondition": predicate,
                    "postcondition": predicate,
                    "status": "running",
                },
            },
        }),
    );
    let before =
        json!({"id": "stage/base/config", "after": [], "members": [old], "origin": "stage"});
    let mut legacy = state(&fixture);
    legacy["applied_lifecycle_topology"]["current"] = json!([before]);
    let graph = &mut legacy["active_operation"]["graph"];
    graph["barriers"] = json!([{
        "id": "stage/base/config", "after": [], "input": [], "output": ["a1"],
        "provenance": ["stage/base/config"],
    }]);
    graph["actions"][0]["topology_authority"]["current"] = json!([before]);
    let mut after = before.clone();
    after["members"] = json!([old, new]);
    graph["actions"][0]["topology_delta"]["advance_current_barriers"] =
        json!([{"before": before, "after": after}]);

    for (id, conflicting_known, reason) in [
        (
            old,
            fixture.known("other"),
            "old Known effect differs from the recorded handoff",
        ),
        (
            new,
            fixture.known("other"),
            "new resource ID is already registered in Known",
        ),
        (
            new,
            fixture.known("target"),
            "new resource ID is already registered in Known at the same target",
        ),
        (
            new,
            fixture.known_copy("other", b"other"),
            "new resource ID is already registered in Known",
        ),
    ] {
        let mut rejected = legacy.clone();
        rejected["resources"][id] = conflicting_known;
        fixture.write("state/loadout/state.json", &rejected.to_string());
        let snapshot = fixture.snapshot();
        expect(
            apply(),
            1,
            &[
                "operation legacy-operation, action a1",
                "base/item -> base/renamed",
                reason,
                "Preserve the state and target and report the failure with the Loadout version",
            ],
        );
        assert_eq!(fixture.snapshot(), snapshot);
    }

    let mut unrelated = legacy;
    unrelated["resources"]["base/another"] = fixture.known("other");
    unrelated["resources"]["base/unrelated"] = fixture.known("other");
    fixture.write("state/loadout/state.json", &unrelated.to_string());
    let snapshot = fixture.snapshot();
    let output = apply();
    assert!(!text(&output).contains("ownership handoff"));
    expect(output, 1, &["duplicate file"]);
    assert_eq!(fixture.snapshot(), snapshot);
}

#[cfg(any(unix, windows))]
#[test]
fn ownership_handoff_to_a_different_stage_is_blocked() {
    let fixture = Fixture::new();
    let config = "../portable/config.yaml";
    fixture.profile("mise", "tools", "~/mise");
    let write_profile = |alias, stage| {
        fixture.write_current_profile(
            "portable/profiles/base.yaml",
            &format!(
                "id: base\nstages: {{early: {{after: []}}, late: {{after: [early]}}}}\nincludes: [{{id: mise, as: {alias}, stage: {stage}}}]\nresources: {{}}\n"
            ),
        );
    };
    write_profile("mise", "early");
    expect(
        fixture
            .command()
            .args(["apply", "--config", config, "--yes"])
            .output()
            .unwrap(),
        0,
        &["apply completed: 1 committed actions"],
    );
    write_profile("mise-config", "late");
    let plan = json_report(
        fixture.run(&["plan", "--config", config, "--format", "json"]),
        2,
    );
    assert_eq!(plan["executable"], false);
    assert_eq!(plan["actions"], json!([]));
    assert!(
        plan["diagnostics"].as_array().unwrap().contains(&json!({
            "kind": "identity_handoff_topology",
            "old_resource_id": "base/mise/tools",
            "new_resource_id": "base/mise-config/tools",
            "fact": "stage/base/early",
        })),
        "{plan}"
    );
}

#[test]
fn plan_conflict_and_runtime_state_error_have_distinct_exit_status() {
    let f = Fixture::new();
    f.write("home/target", "unmanaged");
    expect(
        f.run(&["plan", "--config", "../portable/config.yaml"]),
        2,
        &["blocked", "conflict", "base/item", "target", "other_entry"],
    );
    let output = f.run(&[
        "plan",
        "--config",
        "../portable/config.yaml",
        "--format",
        "json",
    ]);
    assert_eq!(output.status.code(), Some(2), "{}", text(&output));
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["format_version"], FORMAT_VERSION);
    assert_eq!(report["executable"], false);
    assert_eq!(
        report["diagnostics"],
        json!([{
            "kind": "unexpected_target", "resource_id": "base/item",
            "target_path": {"display": f.path("home/target").display().to_string()},
            "observation": {"status": "other_entry", "entry_kind": "regular_file"},
        }])
    );
    for (state, exit_code) in [
        ("invalid", 1),
        (
            "{\"schema_version\":1,\"resources\":{},\"active_operation\":null}",
            2,
        ),
    ] {
        f.write("state/loadout/state.json", state);
        for command in ["plan", "diff"] {
            let args = if command == "plan" {
                vec![command, "--config", "../portable/config.yaml"]
            } else {
                vec![command]
            };
            let result = f.run(&args);
            assert!(!text(&result).contains("conflict"));
            expect(result, exit_code, &["state"]);
        }
        expect(
            f.run(&["validate", "--config", "../portable/config.yaml"]),
            0,
            &["base"],
        );
    }
}

#[test]
fn migration_hint_is_limited_to_supported_legacy_profile_versions() {
    let f = Fixture::new();
    let hint = "loadout migrate --config <config-path>";
    for (version, has_hint) in [
        ("3", true),
        ("6", true),
        ("1", false),
        ("99", false),
        ("'6'", false),
    ] {
        f.write(
            "portable/profiles/base.yaml",
            &format!("schema_version: {version}\nid: base\nresources: {{}}\n"),
        );
        for command in ["validate", "status", "apply"] {
            let output = f.run(&[command, "--config", "../portable/config.yaml"]);
            let report = text(&output);
            assert_eq!(report.contains(hint), has_hint, "{report}");
            expect(output, 2, &["invalid profile schema"]);
        }
    }

    f.write("portable/config.yaml", "schema_version: 6\n");
    let output = f.run(&["validate", "--config", "../portable/config.yaml"]);
    assert!(!text(&output).contains(hint));
    expect(output, 2, &["invalid environment configuration"]);
}

#[test]
fn migration_hint_identifies_legacy_state_before_decoding_the_body() {
    let f = Fixture::new();
    let hint = "loadout migrate --config <config-path>";
    for (version, has_hint) in [("6", true), ("99", false)] {
        f.write(
            "state/loadout/state.json",
            &format!(
                r#"{{"schema_version":{version},"resources":{{}},"applied_lifecycle_topology":{{"current":[],"historical":[]}},"active_operation":null}}"#
            ),
        );
        for args in [
            &["plan", "--config", "../portable/config.yaml"][..],
            &["apply", "--config", "../portable/config.yaml", "--yes"],
            &["diff"],
            &["resolve", "test-op", "test-action"],
        ] {
            let output = f.run(args);
            let report = text(&output);
            assert_eq!(report.contains(hint), has_hint, "{report}");
            assert!(!report.contains("manual_resolutions"), "{report}");
            expect(output, 2, &["unsupported"]);
        }
    }
}

#[test]
fn schema_seven_active_state_refuses_lifecycle_and_migration_without_writes() {
    let fixture = Fixture::new();
    let config = "../portable/config.yaml";
    fixture.write("home/target", "preserve target");
    // The schema gate must refuse to interpret the older operation body.
    fixture.write_state(7, json!({}), json!({"id": "opaque-schema-seven-operation"}));
    for args in [
        &["plan", "--config", config][..],
        &["apply", "--config", config, "--yes"],
    ] {
        let output = fixture.run(args);
        assert!(!text(&output).contains("opaque-schema-seven-operation"));
        expect(output, 2, &["unsupported"]);
    }

    fixture.write(
        "portable/profiles/base.yaml",
        "schema_version: 7\nid: base\nresources: {}\n",
    );
    let output = fixture.run(&["migrate", "--config", config, "--yes"]);
    assert_ne!(output.status.code(), Some(0), "{}", text(&output));
    assert!(
        text(&output).contains("active operation"),
        "{}",
        text(&output)
    );
}

#[test]
fn migration_hint_requires_a_named_state_schema_version() {
    let f = Fixture::new();
    for state in [
        "[6]",
        r#"[6,{},{"current":[],"historical":[]},null,[]]"#,
        r#"{"nested":{"schema_version":6}}"#,
        r#"{"schema_version":"6"}"#,
    ] {
        f.write("state/loadout/state.json", state);
        for (args, exit_code) in [
            (&["diff"][..], 1),
            (&["resolve", "test-op", "test-action"], 2),
        ] {
            let output = f.run(args);
            let report = text(&output);
            assert!(!report.contains("loadout migrate"), "{state}: {report}");
            expect(output, exit_code, &[]);
        }
    }
}

#[test]
fn cli_accepts_parameterized_source_path_with_default_instance_name() {
    let f = Fixture::new();
    f.write("store/alternate", "alternate content\n");
    f.write_current_profile(
        "portable/profiles/reusable.yaml",
        "id: reusable\nparameters: { source-path: string, target-path: string }\nresources:\n  item:\n    type: file\n    properties:\n      kind: file\n      operation: link\n      source: { store: files, path: { parameter: source-path } }\n      target: { parameter: target-path }\n",
    );
    f.write_current_profile(
        "portable/profiles/base.yaml",
        "id: base\nincludes:\n  - id: reusable\n    with: { source-path: alternate, target-path: ~/target }\nresources: {}\n",
    );

    expect(
        f.run(&["validate", "--config", "../portable/config.yaml"]),
        0,
        &["base"],
    );
    expect(
        f.run(&["plan", "--config", "../portable/config.yaml"]),
        0,
        &["base/reusable/item", "create_link"],
    );
    assert!(!f.path("home/target").exists());
    assert!(!f.path("state/loadout/state.json").exists());
}

#[test]
fn cli_rejects_conflicting_default_alias_and_invalid_bound_source_without_mutation() {
    let f = Fixture::new();
    f.write("home/untouched", "unchanged\n");
    f.write_current_profile(
        "portable/profiles/reusable.yaml",
        "id: reusable\nparameters: { source-path: string, target-path: string }\nresources:\n  item:\n    type: file\n    properties:\n      kind: file\n      operation: link\n      source: { store: files, path: { parameter: source-path } }\n      target: { parameter: target-path }\n",
    );
    for (name, includes, diagnostic) in [
        (
            "conflicting alias",
            "  - id: reusable\n    with: { source-path: source, target-path: ~/target }\n  - id: reusable\n    with: { source-path: source, target-path: ~/second }\n",
            "conflicting",
        ),
        (
            "invalid bound source",
            "  - id: reusable\n    with: { source-path: ../outside, target-path: ~/target }\n",
            "invalid source path",
        ),
    ] {
        f.write_current_profile(
            "portable/profiles/base.yaml",
            &format!("id: base\nincludes:\n{includes}resources: {{}}\n"),
        );
        for command in ["validate", "plan"] {
            expect(
                f.run(&[command, "--config", "../portable/config.yaml"]),
                2,
                &[diagnostic],
            );
        }
        let before = f.snapshot();
        let output = f
            .command()
            .args(["apply", "--yes", "--config", "../portable/config.yaml"])
            .output()
            .unwrap();
        expect(output, 2, &[diagnostic]);
        assert_eq!(fs::read(f.path("home/untouched")).unwrap(), b"unchanged\n");
        assert!(!f.path("home/target").exists(), "{name}");
        assert!(!f.path("home/second").exists(), "{name}");
        assert!(!f.path("state/loadout/state.json").exists(), "{name}");
        let after = f.snapshot();
        let non_state = |snapshot: BTreeMap<PathBuf, Vec<u8>>| {
            snapshot
                .into_iter()
                .filter(|(path, _)| !path.starts_with(f.path("state")))
                .collect::<BTreeMap<_, _>>()
        };
        assert_eq!(non_state(after), non_state(before), "{name}");
    }
}

#[test]
fn diff_needs_no_configuration_even_with_unfinished_operation() {
    let f = Fixture::new();
    f.write("config/loadout/loadout.yaml", "invalid");
    fs::remove_file(f.path("portable/config.yaml")).unwrap();
    fs::remove_file(f.path("store/source")).unwrap();
    expect(f.run(&["diff"]), 0, &["Known resources: 0"]);
    let mut actions = serde_json::Map::new();
    let statuses = ["pending", "running", "uncertain", "skipped"];
    for (index, status) in statuses.iter().enumerate() {
        actions.insert(format!("a{index}"), json!({"kind":"create_link","resource_id":format!("base/r{index}"),"target_path":f.path(&format!("home/t{index}")),"precondition":{"target":"missing"},"postcondition":{"target":"expected_link","link_target":f.path("store/source")},"status":status}));
    }
    f.state(json!({}), json!({"id":"operation-fixture","desired_hash":format!("sha256:{}","a".repeat(64)),"actions":actions}));
    let mut snapshot = state(&f);
    snapshot["active_operation"]["skip_reasons"]["a3"] =
        json!({"kind": "global_abort", "initiating_action_id": "a2"});
    f.write("state/loadout/state.json", &snapshot.to_string());
    expect(
        f.run(&["diff"]),
        0,
        &[
            "operation-fixture",
            "pending",
            "running",
            "uncertain",
            "base/r0",
            "base/r1",
            "base/r2",
        ],
    );
    let report = successful_json_report(f.run(&["diff", "--format", "json"]));
    assert_eq!(report["resources"], json!([]));
    assert_eq!(
        report["active_operation"]["operation_id"],
        "operation-fixture"
    );
    let actions = report["active_operation"]["actions"].as_array().unwrap();
    assert_eq!(actions.len(), statuses.len());
    for (index, (action, status)) in actions.iter().zip(statuses).enumerate() {
        assert_eq!(action["action_id"], format!("a{index}"));
        assert_eq!(action["resource_id"], format!("base/r{index}"));
        assert_eq!(action["status"], status);
        assert_eq!(action["kind"], "create_link");
        assert_eq!(
            action["target_path"]["display"],
            f.path(&format!("home/t{index}")).display().to_string(),
        );
    }
    assert_eq!(
        actions[3]["skip_reason"],
        json!({"kind": "global_abort", "initiating_action_id": "a2"}),
    );
}

#[cfg(unix)]
#[test]
fn diff_reports_every_observation_and_noop_plan_succeeds_without_mutation() {
    use std::os::unix::fs::symlink;
    let f = Fixture::new();
    symlink(f.path("store/source"), f.path("home/target")).unwrap();
    f.state(json!({"base/item":f.known("target")}), Value::Null);
    let compact = f.run(&["plan", "--config", "../portable/config.yaml"]);
    assert!(!text(&compact).contains("base/item"));
    expect(
        compact,
        0,
        &["executable", "No changes. Already satisfied: 1"],
    );
    expect(
        f.run(&["plan", "--config", "../portable/config.yaml", "--verbose"]),
        0,
        &[
            "executable",
            "Desired resource: base/item",
            "noop base/item",
            "already satisfied",
        ],
    );
    f.write_current_profile(
        "portable/profiles/base.yaml",
        "id: base\nresources:\n  item:\n    type: file\n    properties:\n      kind: file\n      operation: link\n      source: {store: files, path: source}\n      target: ~/target\n  added:\n    type: file\n    properties:\n      kind: file\n      operation: link\n      source: {store: files, path: source}\n      target: ~/added\n",
    );
    let mixed = f.run(&["apply", "--dry-run", "--config", "../portable/config.yaml"]);
    assert!(!text(&mixed).contains("base/item"));
    expect(
        mixed,
        0,
        &[
            "create_link base/added",
            "Planned actions: 1. Already satisfied: 1.",
        ],
    );
    f.profile("base", "renamed", "~/target");
    expect(
        f.run(&["plan", "--config", "../portable/config.yaml"]),
        0,
        &[
            "replace_ownership",
            "base/item",
            "base/renamed",
            "managed identity handoff",
        ],
    );
    f.profile("base", "item", "~/moved");
    expect(
        f.run(&["plan", "--config", "../portable/config.yaml"]),
        0,
        &["relocate_link", "target", "moved", "target changed"],
    );
    f.write("home/file", "unmanaged");
    symlink(f.path("wrong"), f.path("home/wrong")).unwrap();
    f.state(json!({"base/expected":f.known("target"),"base/missing":f.known("missing"),"base/file":f.known("file"),"base/wrong":f.known("wrong"),"base/unsafe":f.known("absent/target")}), Value::Null);
    fs::remove_file(f.path("store/source")).unwrap();
    let compact = f.run(&["diff"]);
    let explicit = f.run(&["diff", "--format", "text"]);
    assert_eq!(compact.stdout, explicit.stdout);
    assert_eq!(compact.stderr, explicit.stderr);
    assert_eq!(compact.status, explicit.status);
    assert!(!text(&compact).contains("base/expected"));
    expect(
        compact,
        0,
        &[
            "Expected observations: 1.",
            "base/missing",
            "base/file",
            "base/wrong",
            "base/unsafe",
        ],
    );
    expect(
        f.run(&["diff", "--verbose"]),
        0,
        &[
            "base/expected",
            "expected_link",
            "base/missing",
            "missing",
            "base/file",
            "other_entry",
            "base/wrong",
            "other_link",
            "base/unsafe",
            "unsafe_path",
        ],
    );
    let report = successful_json_report(f.run(&["diff", "--format", "json"]));
    assert_eq!(report["resources"].as_array().unwrap().len(), 5);
    assert!(report["active_operation"].is_null());
    for (id, status) in [
        ("base/expected", "expected_link"),
        ("base/missing", "missing"),
        ("base/file", "other_entry"),
        ("base/wrong", "other_link"),
        ("base/unsafe", "unsafe_path"),
    ] {
        let row = observation(&report, id);
        assert_eq!(row["comparison"], "known_to_actual");
        assert_eq!(row["kind"], "file_link");
        assert_eq!(row["result"]["status"], status);
    }
}

#[cfg(unix)]
#[test]
fn diff_reports_independent_drift_and_unfinished_operation_after_observation_failure() {
    let f = Fixture::new();
    // A single overlong component is accepted by the lexical path model, but metadata fails on Unix.
    let overlong = "x".repeat(4096);
    f.state(
        json!({"base/unavailable": f.known(&overlong), "base/z-missing": f.known("missing")}),
        active_link_operation(&f),
    );
    let compact = f.run(&["diff"]);
    assert!(!text(&compact).to_ascii_lowercase().contains("no drift"));
    expect(
        compact,
        1,
        &[
            "base/unavailable",
            "unavailable",
            "base/z-missing",
            "missing",
            "active operation: interrupted-operation",
            "base/pending",
            "pending",
        ],
    );
    let report = json_report(f.run(&["diff", "--format", "json"]), 1);
    assert_unavailable_diff(
        &f,
        &report,
        "observation_failed",
        &f.path("home").join(overlong),
    );
    assert_eq!(
        observation(&report, "base/z-missing")["result"]["status"],
        "missing",
    );
}

#[test]
fn diff_preserves_known_targets_and_unfinished_operation_when_inspector_cannot_initialize() {
    let f = Fixture::new();
    f.state(
        json!({"base/unavailable": f.known("target")}),
        active_link_operation(&f),
    );
    let before = f.snapshot();
    let run = |args: &[&str]| {
        let mut command = f.command_with_home(&f.path("missing-home"));
        command.args(args);
        child::run(command, &f.root)
    };
    let compact = run(&["diff"]);
    assert!(!text(&compact).to_ascii_lowercase().contains("no drift"));
    expect(
        compact,
        1,
        &[
            "base/unavailable",
            f.path("home/target").to_str().unwrap(),
            "unavailable",
            "active operation: interrupted-operation",
            "base/pending",
            "pending",
        ],
    );
    let report = json_report(run(&["diff", "--format", "json"]), 1);
    assert_unavailable_diff(
        &f,
        &report,
        "inspector_initialization",
        &f.path("home/target"),
    );
    assert_eq!(f.snapshot(), before);
}

#[cfg(unix)]
#[test]
fn read_only_processes_do_not_acquire_the_exclusive_state_lock() {
    use std::os::fd::AsRawFd;
    let f = Fixture::new();
    f.write("state/loadout/state.lock", "");
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(f.path("state/loadout/state.lock"))
        .unwrap();
    assert_eq!(
        unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        0
    );
    let config = "../portable/config.yaml";
    f.state(json!({"base/item": f.known("target")}), Value::Null);
    expect(f.run(&["validate", "--config", config]), 0, &["base"]);
    for (args, array) in [
        (&["plan", "--config", config][..], "actions"),
        (&["status", "--config", config], "resources"),
        (&["diff"], "resources"),
        (&["profile", "list", "--config", config], "profiles"),
        (&["resource", "list", "--config", config], "resources"),
        (&["resource", "list", "--known"], "resources"),
        (&["config", "list", "--config", config], "stores"),
    ] {
        let output = cross_format_output(&f, args, 0);
        assert_eq!(
            json_report(output, 0)[array].as_array().unwrap().len(),
            1,
            "{args:?}"
        );
    }
}

#[cfg(unix)]
#[test]
fn noncurrent_profile_apply_rejects_before_lock_or_recovery_with_active_operation() {
    for schema_version in [3, 99] {
        let f = Fixture::new();
        f.state(
            json!({}),
            json!({
                "id":"interrupted-operation",
                "desired_hash":format!("sha256:{}", "a".repeat(64)),
                "actions": {
                    "a1": {
                        "kind":"create_link",
                        "resource_id":"base/pending",
                        "target_path":f.path("home/pending"),
                        "precondition":{"target":"missing"},
                        "postcondition":{"target":"expected_link","link_target":f.path("store/source")},
                        "status":"pending"
                    }
                }
            }),
        );
        f.write(
            "portable/profiles/base.yaml",
            &format!("schema_version: {schema_version}\nid: base\nresources: {{}}\n"),
        );
        let mut witness = StateLockWitness::hold(&f.path("state/loadout/state.lock"));
        let before = f.snapshot();

        let output = f
            .command()
            .args(["apply", "--yes", "--config", "../portable/config.yaml"])
            .output()
            .unwrap();

        expect(
            output,
            2,
            &[&format!(
                "unsupported schema_version {schema_version}; expected {CURRENT_MANAGED_GENERATION}"
            )],
        );
        assert_eq!(
            f.snapshot(),
            before,
            "schema {schema_version} must not acquire the held lock, dispatch recovery, or access a resource route"
        );
        assert_eq!(
            state(&f)["active_operation"]["id"],
            "interrupted-operation",
            "schema {schema_version} must leave the recovery-visible operation intact"
        );
        assert!(
            fs::symlink_metadata(f.path("home/pending")).is_err(),
            "schema {schema_version} must not probe or change the recorded target"
        );
        witness.release();
    }
}

#[test]
fn apply_lock_witness_reports_contention_then_a_post_release_acquisition() {
    let f = Fixture::new();
    #[cfg(windows)]
    f.write_current_profile(
        "portable/profiles/base.yaml",
        "id: base\nresources:\n  item:\n    type: file\n    properties:\n      kind: file\n      operation: copy\n      source: { store: files, path: source }\n      target: ~/target\n",
    );
    f.state(json!({}), Value::Null);
    f.write("state/loadout/state.lock", "");
    let before = f.snapshot();
    let mut witness = StateLockWitness::hold(&f.path("state/loadout/state.lock"));
    let run = |args: &[&str]| {
        let mut command = f.command();
        command.args(args);
        child::run(command, &f.root)
    };
    let config = "../portable/config.yaml";
    let apply = ["apply", "--yes", "--config", config];

    expect(run(&apply), 1, &["state lock is already held"]);
    for args in [
        &["validate", "--config", config][..],
        &["plan", "--config", config],
        &["status", "--config", config],
        &["diff"],
        &["apply", "--dry-run", "--config", config],
    ] {
        expect(run(args), 0, &[]);
    }

    witness.release();
    assert_eq!(
        f.snapshot(),
        before,
        "the contended apply and read-only commands must leave the fixture unchanged"
    );

    expect(run(&apply), 0, &["apply completed: 1 committed actions"]);
    #[cfg(unix)]
    assert!(
        fs::symlink_metadata(f.path("home/target"))
            .unwrap()
            .is_symlink()
    );
    #[cfg(windows)]
    assert_eq!(fs::read(f.path("home/target")).unwrap(), b"content\n");
}

#[cfg(unix)]
#[test]
fn status_reports_a_symlinked_parent_as_unsafe_without_changing_any_fixture_entry() {
    use std::os::unix::fs::symlink;

    let f = Fixture::new();
    fs::create_dir(f.path("outside")).unwrap();
    symlink(f.path("outside"), f.path("home/unsafe")).unwrap();
    f.profile("base", "item", "~/unsafe/target");
    f.state(json!({"base/item":f.known("unsafe/target")}), Value::Null);

    expect(
        f.run(&["status", "--config", "../portable/config.yaml"]),
        0,
        &[
            "desired-to-known: definitions_match",
            "known-to-actual: drifted",
            "unsafe_path",
        ],
    );
}

#[cfg(unix)]
#[test]
fn status_returns_partial_report_after_an_unavailable_desired_target_observation() {
    use std::os::unix::fs::PermissionsExt;

    let f = Fixture::new();
    f.write_current_profile(
        "portable/profiles/base.yaml",
        "id: base\nresources:\n  available:\n    type: file\n    properties:\n      kind: file\n      operation: link\n      source:\n        store: files\n        path: source\n      target: ~/.available\n  unavailable:\n    type: file\n    properties:\n      kind: file\n      operation: link\n      source:\n        store: files\n        path: source\n      target: ~/.blocked/target\n",
    );
    let blocked = f.path("home/.blocked");
    fs::create_dir(&blocked).unwrap();
    let before = f.snapshot();
    fs::set_permissions(&blocked, fs::Permissions::from_mode(0o000)).unwrap();
    let output = f
        .command()
        .args(["status", "--config", "../portable/config.yaml"])
        .output()
        .unwrap();
    let json = f
        .command()
        .args([
            "status",
            "--config",
            "../portable/config.yaml",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    fs::set_permissions(&blocked, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(
        f.snapshot(),
        before,
        "status changed the unavailable fixture"
    );

    assert!(
        !text(&output)
            .to_ascii_lowercase()
            .contains("no differences")
    );
    expect(
        output,
        1,
        &[
            "base/available",
            "missing",
            "base/unavailable",
            "desired-to-actual",
            "unavailable",
        ],
    );
    let report = json_report(json, 1);
    assert_eq!(report["profile_id"], "base");
    assert_eq!(report["diagnostics"], json!([]));
    let blank = observation(&report, "base/unavailable");
    assert_eq!(blank["comparison"], "desired_to_actual");
    assert_eq!(blank["result"]["status"], "unavailable");
    assert_eq!(blank["result"]["reason"], "observation_failed");
    assert_eq!(
        observation(&report, "base/available")["result"]["status"],
        "missing",
    );
}

#[test]
fn diff_does_not_depend_on_runtime_configuration_locations() {
    let f = Fixture::new();
    let before = f.snapshot();
    let output = f
        .command()
        .env("XDG_CONFIG_HOME", "invalid-relative-path")
        .env_remove("APPDATA")
        .arg("diff")
        .output()
        .unwrap();
    expect(output, 0, &["Known resources: 0"]);
    assert_eq!(f.snapshot(), before);
}

#[cfg(unix)]
#[test]
fn unset_xdg_locations_use_only_the_isolated_home_defaults() {
    let f = Fixture::new();
    f.write(
        "home/.config/loadout/loadout.yaml",
        "schema_version: 1\nconfig_path: ~/../portable/config.yaml\n",
    );
    let before = f.snapshot();
    for name in ["validate", "plan", "diff"] {
        let output = f
            .command()
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("XDG_STATE_HOME")
            .arg(name)
            .output()
            .unwrap();
        expect(output, 0, &[]);
        assert_eq!(f.snapshot(), before);
    }
    assert!(!f.path("home/.local/state").exists());
}

#[test]
fn selected_configuration_errors_are_reported_without_creating_state() {
    let f = Fixture::new();
    f.write("config/loadout/loadout.yaml", "schema_version: 99\n");
    expect(
        f.run(&["validate"]),
        2,
        &["runtime configuration", "loadout.yaml"],
    );
    f.write("portable/config.yaml", "schema_version: 99\n");
    expect(
        f.run(&["validate", "--config", "../portable/config.yaml"]),
        2,
        &["environment configuration"],
    );
    f.write(
        "portable/config.yaml",
        "schema_version: 2\ndefault_profile: base\nprofile_discovery:\n  paths: [profiles]\nstores:\n  files:\n    type: local\n    path: ../store\n",
    );
    expect(
        f.run(&["validate", "--config", "../portable/config.yaml"]),
        2,
        &["environment configuration"],
    );
    expect(
        f.run(&["plan", "--config", "../missing.yaml"]),
        1,
        &["configuration", "missing.yaml"],
    );
    assert!(!f.path("state/loadout").exists());
}

#[test]
fn native_absolute_store_and_discovery_paths_and_home_relative_selection_work() {
    let f = Fixture::new();
    f.write(
        "portable/config.yaml",
        &serde_yaml::to_string(&json!({
            "schema_version": 2,"default_profile":"base",
            "profile_discovery":{"paths":[f.path("portable/profiles")]},
            "stores":{"files":{"type":"local","properties":{"path":f.path("store")}}}
        }))
        .unwrap(),
    );
    expect(
        f.run(&["validate", "--config", "~/../portable/config.yaml"]),
        0,
        &["base"],
    );
    expect(
        f.run(&[
            "plan",
            "--config",
            f.path("portable/config.yaml").to_str().unwrap(),
        ]),
        0,
        &["executable", "base/item"],
    );
}

#[cfg(unix)]
#[test]
fn dangling_runtime_selection_is_an_error_and_does_not_fall_back() {
    use std::os::unix::fs::symlink;
    let f = Fixture::new();
    f.write("config/loadout/config.yaml", "schema_version: 2\ndefault_profile: base\nprofile_discovery:\n  paths: [../../portable/profiles]\nstores:\n  files:\n    type: local\n    properties:\n      path: ../../store\n");
    symlink(
        f.path("missing-runtime"),
        f.path("config/loadout/loadout.yaml"),
    )
    .unwrap();
    expect(f.run(&["validate"]), 1, &["loadout.yaml"]);
    expect(
        f.run(&["validate", "--config", "../portable/config.yaml"]),
        0,
        &["base"],
    );
}

fn successful_json_report(output: Output) -> Value {
    assert!(output.stderr.is_empty(), "{}", text(&output));
    json_report(output, 0)
}

fn check_list(fixture: &Fixture, args: &[&str], text_rows: &[&str], expected: Value) {
    let implicit = fixture.run(args);
    let explicit = fixture.run(&[args, &["--format", "text"]].concat());
    assert_eq!(explicit.status.code(), Some(0), "{}", text(&explicit));
    assert_eq!(implicit.stdout, explicit.stdout);
    assert_eq!(implicit.stderr, explicit.stderr);
    assert!(implicit.stderr.is_empty(), "{}", text(&implicit));
    expect(implicit, 0, text_rows);
    assert_eq!(
        successful_json_report(fixture.run(&[args, &["--format", "json"]].concat())),
        expected,
    );
}

fn cross_format_output(fixture: &Fixture, args: &[&str], code: i32) -> Output {
    let default = fixture.run(args);
    let explicit = fixture.run(&[args, &["--format", "text"]].concat());
    assert_eq!(
        default.status.code(),
        Some(code),
        "{args:?}: {}",
        text(&default)
    );
    assert_eq!(explicit.status.code(), default.status.code());
    assert_eq!(explicit.stdout, default.stdout);
    assert_eq!(explicit.stderr, default.stderr);

    let structured = fixture.run(&[args, &["--format", "json"]].concat());
    assert_eq!(
        structured.status.code(),
        default.status.code(),
        "{args:?}: {}",
        text(&structured)
    );
    if default.stdout.is_empty() {
        assert!(
            structured.stdout.is_empty(),
            "{args:?}: {}",
            text(&structured)
        );
        assert!(!default.stderr.is_empty(), "{args:?}");
        assert!(!structured.stderr.is_empty(), "{args:?}");
    }
    structured
}

#[test]
fn empty_reports_share_their_text_exit_status_and_json_envelope() {
    let f = Fixture::new();
    let config = "../portable/config.yaml";
    f.write_current_profile("portable/profiles/base.yaml", "id: base\nresources: {}\n");

    for (args, field) in [
        (&["plan", "--config", config][..], "actions"),
        (&["status", "--config", config], "resources"),
        (&["resource", "list", "--config", config], "resources"),
        (&["resource", "list", "--known"], "resources"),
        (&["diff"], "resources"),
    ] {
        let output = cross_format_output(&f, args, 0);
        assert_eq!(json_report(output, 0)[field], json!([]), "{args:?}");
    }

    fs::remove_file(f.path("portable/profiles/base.yaml")).unwrap();
    f.write(
        "portable/config.yaml",
        "schema_version: 2\nprofile_discovery: {paths: [profiles]}\nstores: {}\n",
    );
    let profiles = cross_format_output(&f, &["profile", "list", "--config", config], 0);
    assert_eq!(json_report(profiles, 0)["profiles"], json!([]));
    let settings = cross_format_output(&f, &["config", "list", "--config", config], 0);
    assert_eq!(json_report(settings, 0)["stores"], json!([]));
    assert!(!f.path("state/loadout").exists());
}

#[test]
fn failure_formats_preserve_exit_classes_and_report_boundaries() {
    let f = Fixture::new();
    let config = "../portable/config.yaml";
    f.write("home/target", "unmanaged target");
    let blocked = cross_format_output(&f, &["plan", "--config", config], 2);
    assert_eq!(json_report(blocked, 2)["executable"], false);

    f.write("state/loadout/state.json", "invalid state");
    for args in [
        &["plan", "--config", config][..],
        &["status", "--config", config],
        &["diff"],
        &["resource", "list", "--known"],
    ] {
        assert!(
            cross_format_output(&f, args, 1).stdout.is_empty(),
            "{args:?}"
        );
    }

    for args in [
        &["profile", "list", "--config", config][..],
        &["resource", "list", "--config", config],
        &["config", "list", "--config", config],
    ] {
        json_report(cross_format_output(&f, args, 0), 0);
    }

    f.state(json!({}), Value::Null);
    f.write("portable/config.yaml", "invalid configuration");
    for args in [
        &["profile", "list", "--config", config][..],
        &["resource", "list", "--config", config],
        &["config", "list", "--config", config],
    ] {
        assert!(
            cross_format_output(&f, args, 2).stdout.is_empty(),
            "{args:?}"
        );
    }
    let status = cross_format_output(&f, &["status", "--config", config], 2);
    assert_eq!(
        json_report(status, 2)["diagnostics"][0]["kind"],
        "desired_unavailable"
    );
    f.write("config/loadout/loadout.yaml", "invalid runtime");
    for args in [&["resource", "list", "--known"][..], &["diff"]] {
        assert_eq!(
            json_report(cross_format_output(&f, args, 0), 0)["resources"],
            json!([])
        );
    }
}

#[test]
fn config_list_distinguishes_a_missing_document_from_io() {
    let f = Fixture::new();
    let path = "../portable/missing.yaml";
    let args = ["config", "list", "--config", path];
    let missing = cross_format_output(&f, &args, 2);
    assert!(missing.stdout.is_empty());
    fs::create_dir(f.path("portable/missing.yaml")).unwrap();
    let io_failure = cross_format_output(&f, &args, 1);
    assert!(io_failure.stdout.is_empty());
}

#[test]
fn list_formats_report_all_profiles_file_resources_and_configuration() {
    let f = Fixture::new();
    f.profile("work", "work-item", "~/work-target");
    f.write("store/directory/file", "directory contents");
    f.write_current_profile(
        "portable/profiles/base.yaml",
        r#"id: base
stages:
  managed: {after: []}
resources:
  link:
    type: file
    stage: managed
    depends_on: [copy]
    properties:
      kind: file
      operation: link
      source: {store: files, path: source}
      target: ~/link
  directory:
    type: file
    properties:
      kind: directory
      operation: link
      source: {store: files, path: directory}
      target: ~/directory
  copy:
    type: file
    properties:
      kind: file
      operation: copy
      source: {store: files, path: source}
      target: ~/copy
"#,
    );
    let path = |name| json!({"display": f.path(name).display().to_string()});
    let config = "../portable/config.yaml";
    let copy_fingerprint = format!("sha256:{:x}", Sha256::digest(b"content\n"));
    let mut copy = json!({
        "resource_id": "base/copy", "kind": "file_copy",
        "source_path": path("store/source"), "target_path": path("home/copy"),
        "content_fingerprint": copy_fingerprint,
    });
    let directory = json!({
        "resource_id": "base/directory", "kind": "directory_link",
        "source_path": path("store/directory"), "target_path": path("home/directory"),
        "link_target": path("store/directory"),
    });
    let link = json!({
        "resource_id": "base/link", "kind": "file_link",
        "source_path": path("store/source"), "target_path": path("home/link"),
        "link_target": path("store/source"),
    });
    let with_orchestration = |mut row: Value, phase, depends_on| {
        row["phase"] = phase;
        row["depends_on"] = depends_on;
        row
    };

    f.write("state/loadout/state.json", "invalid state");
    check_list(
        &f,
        &["profile", "list", "--config", config],
        &["Profiles: 2", "base\nwork\n"],
        json!({
            "format_version": FORMAT_VERSION, "view": "declarations",
            "profiles": [{"profile_id": "base"}, {"profile_id": "work"}],
        }),
    );
    check_list(
        &f,
        &["resource", "list", "--config", config],
        &[
            "Desired resources for base: 3",
            "base/copy: file copy",
            "base/directory: directory link",
            "base/link: file link",
        ],
        json!({
            "format_version": FORMAT_VERSION, "view": "desired", "profile_id": "base",
            "resources": [
                with_orchestration(copy.clone(), Value::Null, json!([])),
                with_orchestration(directory.clone(), Value::Null, json!([])),
                with_orchestration(
                    link.clone(),
                    json!({"phase_id": "stage/base/managed", "source": "profile=base; include_path=base; resource=link; field=stage"}),
                    json!([{"resource_id": "base/copy", "source": "profile=base; include_path=base; resource=link; field=depends_on"}]),
                ),
            ],
        }),
    );

    for default in [Some("base"), None] {
        f.environment(default);
        let display = default.unwrap_or("<unset>");
        check_list(
            &f,
            &["config", "list", "--config", config],
            &[
                &format!(
                    "configuration: {}",
                    f.path("portable/config.yaml").display()
                ),
                &format!("default_profile: {display}"),
                "stores.files.type: local",
                &format!(
                    "stores.files.properties.path: {}",
                    f.path("store").display()
                ),
            ],
            json!({
                "format_version": FORMAT_VERSION, "view": "configuration",
                "configuration_path": path("portable/config.yaml"), "default_profile": default,
                "stores": [{"store_id": "files", "kind": "local", "path": path("store")}],
            }),
        );
    }

    f.state(
        json!({
            "base/link": f.known("link"), "base/copy": f.known_copy("copy", b"previous"),
            "base/directory": f.known_directory_link("store/directory", "directory"),
        }),
        Value::Null,
    );
    f.write("portable/config.yaml", "invalid configuration");
    copy["content_fingerprint"] = json!(format!("sha256:{:x}", Sha256::digest(b"previous")));
    check_list(
        &f,
        &["resource", "list", "--known"],
        &[
            "Known resources: 3",
            "base/copy: file copy",
            "base/directory: directory link",
            "base/link: file link",
        ],
        json!({"format_version": FORMAT_VERSION, "view": "known", "resources": [copy, directory, link]}),
    );
    f.state(json!({}), Value::Null);
    check_list(
        &f,
        &["resource", "list", "--known"],
        &["Known resources: 0"],
        json!({"format_version": FORMAT_VERSION, "view": "known", "resources": []}),
    );
}

#[test]
fn format_options_are_scoped_and_rejected_before_data_access() {
    let f = Fixture::new();
    let unavailable_locations = |args: &[&str]| {
        let mut command = f.command();
        command
            .args(args)
            .env_remove("HOME")
            .env_remove("USERPROFILE");
        child::run(command, &f.root)
    };
    let before = f.snapshot();

    for command in [
        &["profile", "list"][..],
        &["resource", "list"],
        &["config", "list"],
    ] {
        let help = unavailable_locations(&[command, &["--help"]].concat());
        expect(help, 0, &["--format", "text", "json"]);
        let invalid = unavailable_locations(&[command, &["--format", "yaml"]].concat());
        assert!(invalid.stdout.is_empty(), "{}", text(&invalid));
        expect(invalid, 2, &["invalid value", "yaml", "--format"]);
    }
    let known = unavailable_locations(&["resource", "list", "--known", "--format", "yaml"]);
    assert!(known.stdout.is_empty(), "{}", text(&known));
    expect(known, 2, &["invalid value", "yaml", "--format"]);
    for command in ["plan", "status", "diff"] {
        expect(
            unavailable_locations(&[command, "--help"]),
            0,
            &["--format", "text", "json", "--verbose"],
        );
        for (options, diagnostic) in [
            (&["--format", "yaml"][..], "invalid value"),
            (&["--format", "json", "--verbose"][..], "cannot be combined"),
        ] {
            let rejected = unavailable_locations(&[&[command][..], options].concat());
            assert!(rejected.stdout.is_empty(), "{}", text(&rejected));
            expect(rejected, 2, &[diagnostic, "--format"]);
        }
    }

    for command in [
        &["init"][..],
        &["validate"],
        &["apply"],
        &["apply", "--dry-run"],
        &["migrate"],
        &["resolve"],
        &["profile", "show"],
        &["resource", "show"],
        &["config", "path"],
        &["config", "get"],
        &["config", "use"],
        &["config", "set"],
    ] {
        let help = unavailable_locations(&[command, &["--help"]].concat());
        assert_eq!(help.status.code(), Some(0), "{}", text(&help));
        assert!(!text(&help).contains("--format"), "{}", text(&help));
        let rejected = unavailable_locations(&[command, &["--format", "json"]].concat());
        assert!(rejected.stdout.is_empty(), "{}", text(&rejected));
        expect(rejected, 2, &["unexpected argument", "--format"]);
    }
    assert_eq!(f.snapshot(), before);
}

#[cfg(target_os = "linux")]
#[test]
fn config_list_preserves_a_non_utf8_path_in_text_and_json() {
    use std::os::unix::ffi::OsStrExt;

    let f = Fixture::new();
    let configuration = f
        .path("portable")
        .join(std::ffi::OsStr::from_bytes(b"config-\xff.yaml"));
    fs::rename(f.path("portable/config.yaml"), &configuration).unwrap();
    let before = f.snapshot();
    let run = |format| {
        let mut command = f.command();
        command
            .args(["config", "list", "--config"])
            .arg(&configuration);
        command.args(["--format", format]);
        child::run(command, &f.root)
    };
    let text = run("text");
    assert_eq!(text.status.code(), Some(0), "{text:?}");
    assert!(text.stderr.is_empty(), "{text:?}");
    let stdout = std::str::from_utf8(&text.stdout).unwrap();
    let displayed = stdout
        .lines()
        .next()
        .unwrap()
        .strip_prefix("configuration: ")
        .unwrap();
    assert!(displayed.contains('\u{fffd}'), "{displayed}");
    let json = successful_json_report(run("json"));
    assert_eq!(json["format_version"], FORMAT_VERSION);
    let path = &json["configuration_path"];
    assert_eq!(path["display"], displayed);
    assert_eq!(path["native"]["encoding"], "unix_bytes");
    let hex = path["native"]["hex"].as_str().unwrap();
    assert!(
        hex.bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    );
    let decoded = (0..hex.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(&hex[index..index + 2], 16).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(decoded, configuration.as_os_str().as_bytes());
    assert_eq!(f.snapshot(), before);
}

#[test]
fn config_read_commands_report_selected_values_without_mutation() {
    let f = Fixture::new();
    f.write(
        "config/loadout/loadout.yaml",
        "schema_version: 1\nconfig_path: ../../portable/config.yaml\n",
    );
    let portable_path = f.path("portable/config.yaml");
    let output = f.run(&["config", "path"]);
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
    assert_eq!(
        output.stdout,
        format!("{}\n", portable_path.display()).into_bytes()
    );
    assert!(output.stderr.is_empty());
    expect(
        f.run(&["config", "list"]),
        0,
        &[
            &format!("configuration: {}", portable_path.display()),
            "default_profile: base",
            &format!(
                "stores.files.properties.path: {}",
                f.path("store").display()
            ),
        ],
    );
    expect(
        f.run(&["config", "get", "default_profile"]),
        0,
        &["default_profile: base"],
    );
    expect(
        f.run(&[
            "config",
            "get",
            "--config",
            "../portable/config.yaml",
            "stores.files.properties.path",
        ]),
        0,
        &[
            &format!("configuration: {}", portable_path.display()),
            &format!(
                "stores.files.properties.path: {}",
                f.path("store").display()
            ),
        ],
    );
    expect(
        f.run(&["config", "get", "profile_discovery.paths"]),
        2,
        &["unsupported configuration field"],
    );
    expect(
        f.run(&[
            "config",
            "path",
            "--system",
            "--config",
            "../portable/config.yaml",
        ]),
        2,
        &["input error"],
    );
    f.write("config/loadout/loadout.yaml", "invalid");
    f.write("portable/config.yaml", "invalid");
    let system_path = f.path("config/loadout/loadout.yaml");
    let output = f.run(&["config", "path", "--system"]);
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
    assert_eq!(
        output.stdout,
        format!("{}\n", system_path.display()).into_bytes()
    );
    assert!(output.stderr.is_empty());
}

#[test]
fn inspection_commands_render_the_selected_declaration_desired_known_and_status_views() {
    let f = Fixture::new();
    f.profile("work", "work-item", "~/work-target");
    expect(
        f.run(&["profile", "list", "--config", "../portable/config.yaml"]),
        0,
        &["Profiles: 2", "base", "work"],
    );
    expect(
        f.run(&[
            "profile",
            "show",
            "--config",
            "../portable/config.yaml",
            "base",
        ]),
        0,
        &[
            "profile: base",
            "resource item",
            "store files",
            "target ~/target",
        ],
    );
    expect(
        f.run(&["resource", "list", "--config", "../portable/config.yaml"]),
        0,
        &[
            "Desired resources for base: 1",
            "base/item",
            "operation link",
        ],
    );
    expect(
        f.run(&[
            "resource",
            "show",
            "--config",
            "../portable/config.yaml",
            "base/item",
        ]),
        0,
        &["Desired resource for base", "base/item", "source", "target"],
    );
    f.state(json!({"base/item":f.known("target")}), Value::Null);
    expect(
        f.run(&["resource", "list", "--known"]),
        0,
        &["Known resources: 1", "base/item"],
    );
    expect(
        f.run(&["resource", "show", "--known", "base/item"]),
        0,
        &["base/item", "source", "target"],
    );
    expect(
        f.run(&["status", "--config", "../portable/config.yaml"]),
        0,
        &[
            "status profile: base",
            "desired-to-known: definitions_match",
            "drifted",
            "missing",
        ],
    );
    f.state(
        json!({"base/item":f.known("target")}),
        json!({
            "id":"interrupted-operation",
            "desired_hash":format!("sha256:{}", "a".repeat(64)),
            "actions": {
                "a1": {
                    "kind":"create_link",
                    "resource_id":"base/pending",
                    "target_path":f.path("home/pending"),
                    "precondition":{"target":"missing"},
                    "postcondition":{"target":"expected_link","link_target":f.path("store/source")},
                    "status":"pending"
                }
            }
        }),
    );
    expect(
        f.run(&["status", "--config", "../portable/config.yaml"]),
        0,
        &["active_operation: interrupted-operation", "a1", "pending"],
    );
    expect(
        f.run(&["resource", "show", "--known", "base/unknown"]),
        2,
        &["unknown resource ID"],
    );
}

#[test]
fn status_reports_active_operation_when_valid_state_precedes_an_invalid_declaration() {
    let f = Fixture::new();
    f.write(
        "portable/profiles/base.yaml",
        "not: a valid profile declaration\n",
    );
    f.state(json!({}), active_link_operation(&f));
    expect(
        f.run(&["status", "--config", "../portable/config.yaml"]),
        2,
        &[
            "desired_unavailable",
            "active_operation: interrupted-operation",
            "a1",
            "pending",
        ],
    );
    for active in [true, false] {
        let operation = if active {
            active_link_operation(&f)
        } else {
            Value::Null
        };
        f.state(json!({"base/item": f.known("target")}), operation);
        let report = json_report(
            f.run(&[
                "status",
                "--config",
                "../portable/config.yaml",
                "--format",
                "json",
            ]),
            2,
        );
        assert!(report["profile_id"].is_null());
        assert_eq!(report["resources"], json!([]));
        let diagnostics = report["diagnostics"].as_array().unwrap();
        assert_eq!(diagnostics.len(), 1, "{report}");
        assert_eq!(diagnostics[0]["kind"], "desired_unavailable");
        assert_eq!(diagnostics[0]["reason"], "resolution_failed");
        assert!(!diagnostics[0]["message"].as_str().unwrap().is_empty());
        if active {
            assert_active_link_operation(&f, &report);
        } else {
            assert!(report["active_operation"].is_null());
        }
    }
}

#[test]
fn status_stdout_stays_empty_on_configuration_selection_and_state_failures() {
    let f = Fixture::new();
    f.write("state/loadout/state.json", "invalid state");
    f.write("config/loadout/loadout.yaml", "invalid runtime");
    let selected = f.run(&["status", "--format", "json"]);
    assert!(selected.stdout.is_empty(), "{}", text(&selected));
    expect(selected, 2, &["runtime", "loadout.yaml"]);

    fs::remove_file(f.path("portable/config.yaml")).unwrap();
    let state_args = ["status", "--config", "../portable/config.yaml", "--format"];
    for format in ["text", "json"] {
        let output = f.run(&[&state_args[..], &[format]].concat());
        assert!(output.stdout.is_empty(), "{}", text(&output));
        expect(output, 1, &["state"]);
    }
    fs::remove_file(f.path("state/loadout/state.json")).unwrap();
    fs::create_dir(f.path("state/loadout/state.json")).unwrap();
    let output = f.run(&[&state_args[..], &["json"]].concat());
    assert!(output.stdout.is_empty(), "{}", text(&output));
    expect(output, 1, &["state"]);

    fs::remove_dir(f.path("state/loadout/state.json")).unwrap();
    f.state(json!({}), Value::Null);
    let report = json_report(f.run(&[&state_args[..], &["json"]].concat()), 1);
    assert_eq!(report["resources"], json!([]));
    assert_eq!(report["diagnostics"][0]["kind"], "desired_unavailable");
    assert_eq!(report["diagnostics"][0]["reason"], "configuration_read");
    f.write("portable/config.yaml", "invalid portable configuration");
    let report = json_report(f.run(&[&state_args[..], &["json"]].concat()), 2);
    assert_eq!(report["resources"], json!([]));
    assert_eq!(report["diagnostics"][0]["kind"], "desired_unavailable");
    assert_eq!(report["diagnostics"][0]["reason"], "configuration_invalid");
}

#[test]
fn copy_inspection_reports_typed_known_and_desired_only_facts_without_side_effects() {
    let f = Fixture::new();
    f.write_current_profile(
        "portable/profiles/base.yaml",
        "id: base\nresources:\n  copied:\n    type: file\n    properties:\n      kind: file\n      operation: copy\n      source:\n        store: files\n        path: source\n      target: ~/.copy-target\n",
    );
    f.write("home/.copy-target", "content\n");
    f.state(
        json!({"base/copied": f.known_copy(".copy-target", b"content\n")}),
        Value::Null,
    );

    let diff = f.run(&["diff"]);
    assert!(!text(&diff).contains("base/copied"));
    expect(
        diff,
        0,
        &["Known resources: 1", "Expected observations: 1."],
    );
    expect(
        f.run(&["diff", "--verbose"]),
        0,
        &["base/copied", "expected_copy"],
    );
    f.write("store/source", "new source bytes\n");
    let status = ["status", "--config", "../portable/config.yaml"];
    let compact = f.run(&status);
    let explicit = f.run(&[&status[..], &["--format", "text"]].concat());
    assert_eq!(compact.stdout, explicit.stdout);
    assert_eq!(compact.stderr, explicit.stderr);
    assert_eq!(compact.status, explicit.status);
    assert!(!text(&compact).contains("base/copied"));
    expect(compact, 0, &["Healthy resources: 1."]);
    expect(
        f.run(&[&status[..], &["--verbose"]].concat()),
        0,
        &[
            "definitions_match",
            "recorded_and_expected",
            "expected_copy",
        ],
    );
    let report = successful_json_report(f.run(&[&status[..], &["--format", "json"]].concat()));
    assert_eq!(report["profile_id"], "base");
    assert_eq!(report["diagnostics"], json!([]));
    let row = &report["resources"][0];
    assert_eq!(row["resource_id"], "base/copied");
    assert_eq!(row["relationship"], "definitions_match");
    let applied = format!("sha256:{:x}", Sha256::digest(b"content\n"));
    let current = format!("sha256:{:x}", Sha256::digest(b"new source bytes\n"));
    assert_eq!(row["known"]["content_fingerprint"], applied);
    assert_eq!(row["desired"]["content_fingerprint"], current);
    let observed = observation(&report, "base/copied");
    assert_eq!(observed["comparison"], "known_to_actual");
    assert_eq!(observed["result"]["status"], "expected_copy");
    assert_eq!(observed["result"]["content_fingerprint"], applied);
    expect(
        f.run(&["plan", "--config", "../portable/config.yaml"]),
        0,
        &["replace_copy", "base/copied"],
    );

    f.write_current_profile(
        "portable/profiles/base.yaml",
        "id: base\nresources:\n  copied:\n    type: file\n    properties:\n      kind: file\n      operation: link\n      source:\n        store: files\n        path: source\n      target: ~/.copy-target\n",
    );
    expect(
        f.run(&["status", "--config", "../portable/config.yaml"]),
        0,
        &[
            "definition_changed",
            "known-to-actual: expected_copy",
            "expected_copy",
        ],
    );

    let desired_only = Fixture::new();
    desired_only.write_current_profile(
        "portable/profiles/base.yaml",
        "id: base\nresources:\n  copied:\n    type: file\n    properties:\n      kind: file\n      operation: copy\n      source:\n        store: files\n        path: source\n      target: ~/.copy-target\n",
    );
    desired_only.write("home/.copy-target", "content\n");
    expect(
        desired_only.run(&["status", "--config", "../portable/config.yaml"]),
        0,
        &[
            "desired_only",
            "desired_target_observation",
            "other_regular_file",
        ],
    );
    desired_only.state(
        json!({"base/old-copy": desired_only.known_copy("owned", b"content\n")}),
        Value::Null,
    );
    desired_only.write("home/owned", "content\n");
    expect(
        desired_only.run(&status),
        0,
        &[
            "Healthy resources: 0.",
            "base/copied: desired-to-known: desired_only",
            "base/old-copy: desired-to-known: known_only",
            "expected_copy",
        ],
    );
    let report =
        successful_json_report(desired_only.run(&[&status[..], &["--format", "json"]].concat()));
    assert_eq!(report["resources"][0]["resource_id"], "base/copied");
    assert_eq!(report["resources"][0]["relationship"], "desired_only");
    assert!(report["resources"][0]["known"].is_null());
    assert_eq!(report["resources"][1]["resource_id"], "base/old-copy");
    assert_eq!(report["resources"][1]["relationship"], "known_only");
    assert!(report["resources"][1]["desired"].is_null());
    assert_eq!(
        observation(&report, "base/old-copy")["result"]["status"],
        "expected_copy",
    );

    f.write_current_profile(
        "portable/profiles/base.yaml",
        "id: base\nresources:\n  copied:\n    type: file\n    properties:\n      kind: file\n      operation: copy\n      source:\n        store: files\n        path: source\n      target: ~/.copy-target\n",
    );
    f.write("home/.copy-target", "drifted\n");
    expect(f.run(&["diff"]), 0, &["base/copied", "other_regular_file"]);
    expect(
        f.run(&["status", "--config", "../portable/config.yaml"]),
        0,
        &["definitions_match", "drifted", "other_regular_file"],
    );
}

#[cfg(any(unix, windows))]
#[test]
fn copy_create_applies_exact_source_bytes_and_commits_known_state() {
    let f = Fixture::new();
    f.write_current_profile(
        "portable/profiles/base.yaml",
        "id: base\nresources:\n  copied:\n    type: file\n    properties:\n      kind: file\n      operation: copy\n      source:\n        store: files\n        path: source\n      target: ~/.copy-target\n",
    );
    let target = f.path("home/.copy-target");
    assert!(fs::symlink_metadata(&target).is_err());
    assert!(!f.path("state/loadout/state.json").exists());
    let output = f
        .command()
        .args(["apply", "--yes", "--config", "../portable/config.yaml"])
        .output()
        .unwrap();

    expect(
        output,
        0,
        &["create_copy", "apply completed: 1 committed actions"],
    );
    assert_eq!(fs::read(&target).unwrap(), b"content\n");
    let state =
        serde_json::from_slice::<Value>(&fs::read(f.path("state/loadout/state.json")).unwrap())
            .unwrap();
    assert_eq!(
        state["resources"],
        json!({"base/copied": f.known_copy(".copy-target", b"content\n")})
    );
    assert!(state["active_operation"].is_null());
}

#[cfg(any(unix, windows))]
#[test]
fn directory_link_create_applies_and_commits_known_only_after_verification() {
    let f = Fixture::new();
    fs::create_dir_all(f.path("store/nvim")).unwrap();
    fs::create_dir_all(f.path("home/.config")).unwrap();
    f.write_current_profile(
        "portable/profiles/base.yaml",
        "id: base\nresources:\n  nvim:\n    type: file\n    properties:\n      kind: directory\n      operation: link\n      source:\n        store: files\n        path: nvim\n      target: ~/.config/nvim\n",
    );
    let target = f.path("home/.config/nvim");
    let output = f
        .command()
        .args(["apply", "--yes", "--config", "../portable/config.yaml"])
        .output()
        .unwrap();
    expect(
        output,
        0,
        &[
            "create_directory_link",
            "apply completed: 1 committed actions",
        ],
    );
    assert_eq!(fs::read_link(&target).unwrap(), f.path("store/nvim"));
    let state: Value =
        serde_json::from_slice(&fs::read(f.path("state/loadout/state.json")).unwrap()).unwrap();
    assert_eq!(
        state["resources"],
        json!({"base/nvim": f.known_directory_link("store/nvim", ".config/nvim")})
    );
    assert!(state["active_operation"].is_null());
}

#[cfg(unix)]
#[test]
fn directory_link_is_reported_by_read_only_commands_without_mutation() {
    use std::os::unix::fs::symlink;

    let f = Fixture::new();
    fs::create_dir_all(f.path("store/nvim")).unwrap();
    fs::create_dir_all(f.path("home/.config")).unwrap();
    symlink(f.path("store/nvim"), f.path("home/.config/nvim")).unwrap();
    f.write_current_profile(
        "portable/profiles/base.yaml",
        "id: base\nresources:\n  nvim:\n    type: file\n    properties:\n      kind: directory\n      operation: link\n      source:\n        store: files\n        path: nvim\n      target: ~/.config/nvim\n",
    );
    f.state(
        json!({"base/nvim": f.known_directory_link("store/nvim", ".config/nvim")}),
        Value::Null,
    );

    expect(
        f.run(&["validate", "--config", "../portable/config.yaml"]),
        0,
        &["valid profile: base"],
    );
    expect(
        f.run(&["plan", "--config", "../portable/config.yaml", "--verbose"]),
        0,
        &[
            "executable",
            "profile base",
            "noop",
            "base/nvim",
            ".config/nvim",
            "already satisfied",
        ],
    );
    expect(
        f.run(&[
            "apply",
            "--dry-run",
            "--config",
            "../portable/config.yaml",
            "--verbose",
        ]),
        0,
        &[
            "profile base",
            "executable plan",
            "noop",
            "base/nvim",
            ".config/nvim",
            "already satisfied",
        ],
    );
    expect(
        f.run(&["diff", "--verbose"]),
        0,
        &["base/nvim", "expected_directory_link"],
    );
    expect(
        f.run(&["status", "--config", "../portable/config.yaml", "--verbose"]),
        0,
        &[
            "base/nvim: desired-to-known: definitions_match",
            "recorded_and_expected",
            "expected_directory_link",
        ],
    );
    expect(
        f.run(&[
            "profile",
            "show",
            "--config",
            "../portable/config.yaml",
            "base",
        ]),
        0,
        &["resource nvim: directory link"],
    );
    expect(
        f.run(&["resource", "list", "--config", "../portable/config.yaml"]),
        0,
        &["base/nvim: directory link"],
    );
    expect(
        f.run(&["resource", "show", "--known", "base/nvim"]),
        0,
        &["base/nvim: directory link"],
    );
}

#[cfg(any(unix, windows))]
#[test]
fn directory_link_replace_relocate_handoff_and_remove_commit_the_verified_effect() {
    let f = Fixture::new();
    fs::create_dir_all(f.path("store/old")).unwrap();
    fs::create_dir_all(f.path("store/new")).unwrap();
    fs::create_dir_all(f.path("home/.config")).unwrap();
    let profile = |resource: &str, source: &str, target: &str| {
        format!(
            "schema_version: {CURRENT_MANAGED_GENERATION}\nid: base\nresources:\n  {resource}:\n    type: file\n    properties:\n      kind: directory\n      operation: link\n      source:\n        store: files\n        path: {source}\n      target: ~/{target}\n"
        )
    };
    f.write(
        "portable/profiles/base.yaml",
        &profile("nvim", "old", ".config/nvim"),
    );
    expect(
        f.command()
            .args(["apply", "--yes", "--config", "../portable/config.yaml"])
            .output()
            .unwrap(),
        0,
        &["create_directory_link"],
    );

    f.write(
        "portable/profiles/base.yaml",
        &profile("nvim", "new", ".config/nvim"),
    );
    expect(
        f.command()
            .args(["apply", "--yes", "--config", "../portable/config.yaml"])
            .output()
            .unwrap(),
        0,
        &["replace_directory_link"],
    );
    assert_eq!(
        fs::read_link(f.path("home/.config/nvim")).unwrap(),
        f.path("store/new")
    );

    f.write(
        "portable/profiles/base.yaml",
        &profile("nvim", "new", ".config/nvim-next"),
    );
    expect(
        f.command()
            .args(["apply", "--yes", "--config", "../portable/config.yaml"])
            .output()
            .unwrap(),
        0,
        &["relocate_directory_link"],
    );
    assert!(fs::symlink_metadata(f.path("home/.config/nvim")).is_err());
    assert_eq!(
        fs::read_link(f.path("home/.config/nvim-next")).unwrap(),
        f.path("store/new")
    );

    f.write(
        "portable/profiles/base.yaml",
        &profile("editor", "new", ".config/nvim-next"),
    );
    expect(
        f.command()
            .args(["apply", "--yes", "--config", "../portable/config.yaml"])
            .output()
            .unwrap(),
        0,
        &["replace_ownership"],
    );
    let state_after_handoff = state(&f);
    assert_eq!(
        state_after_handoff["resources"],
        json!({"base/editor": f.known_directory_link("store/new", ".config/nvim-next")})
    );

    f.write_current_profile("portable/profiles/base.yaml", "id: base\nresources: {}\n");
    expect(
        f.command()
            .args(["apply", "--yes", "--config", "../portable/config.yaml"])
            .output()
            .unwrap(),
        0,
        &["remove_directory_link"],
    );
    assert!(fs::symlink_metadata(f.path("home/.config/nvim-next")).is_err());
    assert_eq!(state(&f)["resources"], json!({}));
}

#[cfg(unix)]
#[test]
fn directory_link_rejections_preserve_target_store_and_state() {
    use std::os::unix::fs::symlink;

    let profile = "id: base\nresources:\n  nvim:\n    type: file\n    properties:\n      kind: directory\n      operation: link\n      source:\n        store: files\n        path: nvim\n      target: ~/.config/nvim\n";
    for rejection in ["unmanaged-target", "unsafe-parent", "unsafe-source"] {
        let f = Fixture::new();
        fs::create_dir_all(f.path("store/nvim")).unwrap();
        fs::create_dir_all(f.path("home/.config")).unwrap();
        f.write_current_profile("portable/profiles/base.yaml", profile);
        match rejection {
            "unmanaged-target" => {
                symlink(f.path("store/nvim"), f.path("home/.config/nvim")).unwrap()
            }
            "unsafe-parent" => {
                fs::remove_dir(f.path("home/.config")).unwrap();
                symlink(f.path("store/nvim"), f.path("home/.config")).unwrap();
            }
            "unsafe-source" => {
                fs::remove_dir(f.path("store/nvim")).unwrap();
                fs::create_dir_all(f.path("store/real-nvim")).unwrap();
                symlink(f.path("store/real-nvim"), f.path("store/nvim")).unwrap();
            }
            _ => unreachable!(),
        }
        let state_root = f.path("state");
        let before = f
            .snapshot()
            .into_iter()
            .filter(|(path, _)| !path.starts_with(&state_root))
            .collect::<BTreeMap<_, _>>();
        let output = f
            .command()
            .args(["apply", "--yes", "--config", "../portable/config.yaml"])
            .output()
            .unwrap();
        assert_ne!(
            output.status.code(),
            Some(0),
            "{rejection}: {}",
            text(&output)
        );
        let after = f
            .snapshot()
            .into_iter()
            .filter(|(path, _)| !path.starts_with(&state_root))
            .collect::<BTreeMap<_, _>>();
        assert_eq!(after, before, "{rejection}");
        assert!(!f.path("state/loadout/state.json").exists(), "{rejection}");
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
#[test]
fn copy_capability_preflight_rejection_creates_no_operation_or_target() {
    let f = Fixture::new();
    f.write_current_profile(
        "portable/profiles/base.yaml",
        "id: base\nresources:\n  copied:\n    type: file\n    properties:\n      kind: file\n      operation: copy\n      source:\n        store: files\n        path: source\n      target: ~/.copy-target\n",
    );

    expect(
        f.command()
            .args(["apply", "--yes", "--config", "../portable/config.yaml"])
            .output()
            .unwrap(),
        2,
        &[
            "apply failed during Preflight",
            "file-copy publication capability is unsupported",
        ],
    );
    assert!(fs::symlink_metadata(f.path("home/.copy-target")).is_err());
    assert!(!f.path("state/loadout/state.json").exists());
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
#[test]
fn copy_replace_relocate_and_remove_fail_preflight_without_mutating_target_or_state() {
    let replace = Fixture::new();
    replace.write_current_profile(
        "portable/profiles/base.yaml",
        "id: base\nresources:\n  item:\n    type: file\n    properties:\n      kind: file\n      operation: copy\n      source:\n        store: files\n        path: source\n      target: ~/.copy-target\n",
    );
    replace.write("store/source", "new\n");
    replace.write("home/.copy-target", "old\n");
    replace.state(
        json!({"base/item": replace.known_copy(".copy-target", b"old\n")}),
        Value::Null,
    );
    let before_target = fs::read(replace.path("home/.copy-target")).unwrap();
    let before_state = fs::read(replace.path("state/loadout/state.json")).unwrap();
    expect(
        replace
            .command()
            .args(["apply", "--yes", "--config", "../portable/config.yaml"])
            .output()
            .unwrap(),
        2,
        &[
            "apply failed during Preflight",
            "file-copy publication capability is unsupported",
        ],
    );
    assert_eq!(
        fs::read(replace.path("home/.copy-target")).unwrap(),
        before_target
    );
    assert_eq!(
        fs::read(replace.path("state/loadout/state.json")).unwrap(),
        before_state
    );

    let relocate = Fixture::new();
    relocate.write_current_profile(
        "portable/profiles/base.yaml",
        "id: base\nresources:\n  item:\n    type: file\n    properties:\n      kind: file\n      operation: copy\n      source:\n        store: files\n        path: source\n      target: ~/.new-target\n",
    );
    relocate.write("home/.old-target", "content\n");
    relocate.state(
        json!({"base/item": relocate.known_copy(".old-target", b"content\n")}),
        Value::Null,
    );
    let before_target = fs::read(relocate.path("home/.old-target")).unwrap();
    let before_state = fs::read(relocate.path("state/loadout/state.json")).unwrap();
    expect(
        relocate
            .command()
            .args(["apply", "--yes", "--config", "../portable/config.yaml"])
            .output()
            .unwrap(),
        2,
        &[
            "apply failed during Preflight",
            "file-copy publication capability is unsupported",
        ],
    );
    assert_eq!(
        fs::read(relocate.path("home/.old-target")).unwrap(),
        before_target
    );
    assert!(fs::symlink_metadata(relocate.path("home/.new-target")).is_err());
    assert_eq!(
        fs::read(relocate.path("state/loadout/state.json")).unwrap(),
        before_state
    );

    let remove = Fixture::new();
    remove.write_current_profile("portable/profiles/base.yaml", "id: base\nresources: {}\n");
    remove.write("home/.copy-target", "content\n");
    remove.state(
        json!({"base/item": remove.known_copy(".copy-target", b"content\n")}),
        Value::Null,
    );
    let before_target = fs::read(remove.path("home/.copy-target")).unwrap();
    let before_state = fs::read(remove.path("state/loadout/state.json")).unwrap();
    expect(
        remove
            .command()
            .args(["apply", "--yes", "--config", "../portable/config.yaml"])
            .output()
            .unwrap(),
        2,
        &[
            "apply failed during Preflight",
            "file-copy publication capability is unsupported",
        ],
    );
    assert_eq!(
        fs::read(remove.path("home/.copy-target")).unwrap(),
        before_target
    );
    assert_eq!(
        fs::read(remove.path("state/loadout/state.json")).unwrap(),
        before_state
    );
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
#[test]
fn copy_handoffs_fail_preflight_without_mutating_target_or_state() {
    let link_to_copy = Fixture::new();
    let target = link_to_copy.path("home/.handoff");
    #[cfg(unix)]
    std::os::unix::fs::symlink(link_to_copy.path("store/source"), &target).unwrap();
    #[cfg(windows)]
    std::os::windows::fs::symlink_file(link_to_copy.path("store/source"), &target).unwrap();
    link_to_copy.state(
        json!({"base/item": link_to_copy.known(".handoff")}),
        Value::Null,
    );
    link_to_copy.write_current_profile("portable/profiles/base.yaml", "id: base\nresources:\n  item:\n    type: file\n    properties:\n      kind: file\n      operation: copy\n      source:\n        store: files\n        path: source\n      target: ~/.handoff\n");
    let before_target = fs::read_link(&target).unwrap();
    let before_state = fs::read(link_to_copy.path("state/loadout/state.json")).unwrap();
    expect(
        link_to_copy
            .command()
            .args(["apply", "--yes", "--config", "../portable/config.yaml"])
            .output()
            .unwrap(),
        2,
        &[
            "apply failed during Preflight",
            "file-copy publication capability is unsupported",
        ],
    );
    assert_eq!(fs::read_link(&target).unwrap(), before_target);
    assert_eq!(
        fs::read(link_to_copy.path("state/loadout/state.json")).unwrap(),
        before_state
    );

    let copy_to_link = Fixture::new();
    let target = copy_to_link.path("home/.handoff");
    fs::write(&target, b"content\n").unwrap();
    copy_to_link.state(
        json!({"base/item": copy_to_link.known_copy(".handoff", b"content\n")}),
        Value::Null,
    );
    copy_to_link.profile("base", "item", "~/.handoff");
    let before_target = fs::read(&target).unwrap();
    let before_state = fs::read(copy_to_link.path("state/loadout/state.json")).unwrap();
    expect(
        copy_to_link
            .command()
            .args(["apply", "--yes", "--config", "../portable/config.yaml"])
            .output()
            .unwrap(),
        2,
        &[
            "apply failed during Preflight",
            "file-copy publication capability is unsupported",
        ],
    );
    assert_eq!(fs::read(&target).unwrap(), before_target);
    assert_eq!(
        fs::read(copy_to_link.path("state/loadout/state.json")).unwrap(),
        before_state
    );
}

#[cfg(any(unix, windows))]
#[test]
fn sequential_copy_actions_apply_and_commit_known_state() {
    let candidate = std::env::var_os("LOADOUT_DIRECTORY_COPY_CUTOVER_BIN").map(PathBuf::from);
    let binary = candidate
        .as_deref()
        .unwrap_or_else(|| Path::new(env!("CARGO_BIN_EXE_loadout")));
    let new_fixture = || Fixture::with_binary(binary);
    let probe = new_fixture();
    expect(
        probe.command().arg("init").output().unwrap(),
        0,
        &["initialized"],
    );
    let profile: serde_yaml::Value =
        serde_yaml::from_slice(&fs::read(probe.path("cwd/.loadout/profiles/base.yaml")).unwrap())
            .unwrap();
    let generation = profile["schema_version"].as_u64().unwrap();
    assert_eq!(generation, u64::from(CURRENT_MANAGED_GENERATION));
    let write_profile = |fixture: &Fixture, resources: &str| {
        fixture.write(
            "portable/profiles/base.yaml",
            &format!("schema_version: {generation}\nid: base\nresources:{resources}"),
        );
    };
    let copy_profile = |fixture: &Fixture, target: &str| {
        write_profile(
            fixture,
            &format!(
                "\n  item:\n    type: file\n    properties: {{ kind: file, operation: copy, source: {{ store: files, path: source }}, target: {target} }}\n",
            ),
        );
    };
    let seed_state = |fixture: &Fixture, known| {
        fixture.write_state(generation, json!({"base/item": known}), Value::Null);
    };

    let create = new_fixture();
    copy_profile(&create, "~/.copy-target");
    expect(
        create
            .command()
            .args(["apply", "--yes", "--config", "../portable/config.yaml"])
            .output()
            .unwrap(),
        0,
        &["create_copy", "apply completed: 1 committed actions"],
    );
    assert_eq!(
        fs::read(create.path("home/.copy-target")).unwrap(),
        b"content\n"
    );
    assert_eq!(state(&create)["schema_version"], generation);
    assert_eq!(
        state(&create)["resources"],
        json!({"base/item": create.known_copy(".copy-target", b"content\n")})
    );

    let replace = new_fixture();
    replace.write("store/source", "new\n");
    replace.write("home/.copy-target", "old\n");
    seed_state(&replace, replace.known_copy(".copy-target", b"old\n"));
    copy_profile(&replace, "~/.copy-target");
    expect(
        replace
            .command()
            .args(["apply", "--yes", "--config", "../portable/config.yaml"])
            .output()
            .unwrap(),
        0,
        &["replace_copy", "apply completed: 1 committed actions"],
    );
    assert_eq!(
        fs::read(replace.path("home/.copy-target")).unwrap(),
        b"new\n"
    );
    assert_eq!(
        state(&replace)["resources"],
        json!({"base/item": replace.known_copy(".copy-target", b"new\n")})
    );

    let relocate = new_fixture();
    relocate.write("home/.old-target", "content\n");
    seed_state(&relocate, relocate.known_copy(".old-target", b"content\n"));
    copy_profile(&relocate, "~/.new-target");
    expect(
        relocate
            .command()
            .args(["apply", "--yes", "--config", "../portable/config.yaml"])
            .output()
            .unwrap(),
        0,
        &["relocate_copy", "apply completed: 1 committed actions"],
    );
    assert!(fs::symlink_metadata(relocate.path("home/.old-target")).is_err());
    assert_eq!(
        fs::read(relocate.path("home/.new-target")).unwrap(),
        b"content\n"
    );
    assert_eq!(
        state(&relocate)["resources"],
        json!({"base/item": relocate.known_copy(".new-target", b"content\n")})
    );

    let remove = new_fixture();
    write_profile(&remove, " {}\n");
    remove.write("home/.copy-target", "content\n");
    seed_state(&remove, remove.known_copy(".copy-target", b"content\n"));
    expect(
        remove
            .command()
            .args(["apply", "--yes", "--config", "../portable/config.yaml"])
            .output()
            .unwrap(),
        0,
        &["remove_copy", "apply completed: 1 committed actions"],
    );
    assert!(fs::symlink_metadata(remove.path("home/.copy-target")).is_err());
    assert!(state(&remove)["resources"].as_object().unwrap().is_empty());

    let link_to_copy = new_fixture();
    let target = link_to_copy.path("home/.handoff");
    #[cfg(unix)]
    std::os::unix::fs::symlink(link_to_copy.path("store/source"), &target).unwrap();
    #[cfg(windows)]
    std::os::windows::fs::symlink_file(link_to_copy.path("store/source"), &target).unwrap();
    seed_state(&link_to_copy, link_to_copy.known(".handoff"));
    copy_profile(&link_to_copy, "~/.handoff");
    expect(
        link_to_copy
            .command()
            .args(["apply", "--yes", "--config", "../portable/config.yaml"])
            .output()
            .unwrap(),
        0,
        &["replace_effect", "apply completed: 1 committed actions"],
    );
    assert_eq!(fs::read(&target).unwrap(), b"content\n");
    assert_eq!(
        state(&link_to_copy)["resources"],
        json!({"base/item": link_to_copy.known_copy(".handoff", b"content\n")})
    );

    let copy_to_link = new_fixture();
    let target = copy_to_link.path("home/.handoff");
    fs::write(&target, b"content\n").unwrap();
    seed_state(
        &copy_to_link,
        copy_to_link.known_copy(".handoff", b"content\n"),
    );
    write_profile(
        &copy_to_link,
        "\n  item:\n    type: file\n    properties: { kind: file, operation: link, source: { store: files, path: source }, target: ~/.handoff }\n",
    );
    expect(
        copy_to_link
            .command()
            .args(["apply", "--yes", "--config", "../portable/config.yaml"])
            .output()
            .unwrap(),
        0,
        &["replace_effect", "apply completed: 1 committed actions"],
    );
    assert_eq!(
        fs::read_link(&target).unwrap(),
        copy_to_link.path("store/source")
    );
    assert_eq!(
        state(&copy_to_link)["resources"],
        json!({"base/item": copy_to_link.known(".handoff")})
    );
}

#[cfg(target_os = "macos")]
#[test]
fn copy_recovery_closes_a_retained_create_before_applying_a_fresh_copy_on_apfs() {
    let f = Fixture::new();
    f.write_current_profile(
        "portable/profiles/base.yaml",
        "id: base\nresources:\n  copied:\n    type: file\n    properties:\n      kind: file\n      operation: copy\n      source:\n        store: files\n        path: source\n      target: ~/.copy-target\n",
    );
    let fingerprint = format!("sha256:{:x}", Sha256::digest(b"content\n"));
    f.state(
        json!({}),
        json!({
            "id": "recover-copy-create",
            "desired_hash": format!("sha256:{}", "a".repeat(64)),
            "actions": {"a1": {
                "kind": "create_copy",
                "resource_id": "base/copied",
                "target_path": f.path("home/.copy-target"),
                "source_path": f.path("store/source"),
                "content_fingerprint": fingerprint,
                "temporary_path": f.path("home/.loadout-copy-a1"),
                "final_effect": {
                    "kind": "file_copy",
                    "source_path": f.path("store/source"),
                    "target_path": f.path("home/.copy-target"),
                    "content_fingerprint": fingerprint
                },
                "precondition": {"target": "missing"},
                "postcondition": {"target": "expected_copy", "content_fingerprint": fingerprint},
                "temporary_staged": false,
                "publication_attempted": false,
                "status": "running"
            }}
        }),
    );
    let before_target = fs::symlink_metadata(f.path("home/.copy-target")).is_err();
    let before_temporary = fs::symlink_metadata(f.path("home/.loadout-copy-a1")).is_err();

    expect(
        f.command()
            .args(["apply", "--yes", "--config", "../portable/config.yaml"])
            .output()
            .unwrap(),
        0,
        &["create_copy", "apply completed: 1 committed actions"],
    );
    assert!(before_target && before_temporary);
    assert_eq!(fs::read(f.path("home/.copy-target")).unwrap(), b"content\n");
    assert!(fs::symlink_metadata(f.path("home/.loadout-copy-a1")).is_err());
    let recovered =
        serde_json::from_slice::<Value>(&fs::read(f.path("state/loadout/state.json")).unwrap())
            .unwrap();
    assert!(recovered["active_operation"].is_null());
    assert_eq!(
        recovered["resources"],
        json!({"base/copied": f.known_copy(".copy-target", b"content\n")})
    );
}

#[test]
fn copy_recovery_keeps_matching_create_uncertain_and_blocks_a_fresh_plan() {
    let f = Fixture::new();
    f.write_current_profile(
        "portable/profiles/base.yaml",
        "id: base\nresources:\n  copied:\n    type: file\n    properties:\n      kind: file\n      operation: copy\n      source:\n        store: files\n        path: source\n      target: ~/.copy-target\n",
    );
    let fingerprint = format!("sha256:{:x}", Sha256::digest(b"content\n"));
    f.state(
        json!({}),
        json!({
            "id": "uncertain-copy-create",
            "desired_hash": format!("sha256:{}", "a".repeat(64)),
            "actions": {"a1": {
                "kind": "create_copy",
                "resource_id": "base/copied",
                "target_path": f.path("home/.copy-target"),
                "source_path": f.path("store/source"),
                "content_fingerprint": fingerprint,
                "temporary_path": f.path("home/.loadout-copy-a1"),
                "final_effect": {
                    "kind": "file_copy",
                    "source_path": f.path("store/source"),
                    "target_path": f.path("home/.copy-target"),
                    "content_fingerprint": fingerprint
                },
                "precondition": {"target": "missing"},
                "postcondition": {"target": "expected_copy", "content_fingerprint": fingerprint},
                "temporary_staged": false,
                "publication_attempted": false,
                "status": "running"
            }}
        }),
    );
    fs::write(f.path("home/.copy-target"), b"content\n").unwrap();

    expect(
        f.command()
            .args(["apply", "--yes", "--config", "../portable/config.yaml"])
            .output()
            .unwrap(),
        2,
        &[
            "apply failed during Recovery",
            if CURRENT_MANAGED_GENERATION >= 8 {
                "unresolved operation uncertain-copy-create"
            } else {
                "must be recovered"
            },
        ],
    );
    assert_eq!(fs::read(f.path("home/.copy-target")).unwrap(), b"content\n");
    let state =
        serde_json::from_slice::<Value>(&fs::read(f.path("state/loadout/state.json")).unwrap())
            .unwrap();
    assert_eq!(state["resources"], json!({}));
    assert_eq!(
        state["active_operation"]["actions"]["a1"]["status"],
        "uncertain"
    );
}

#[test]
fn copy_replacement_recovery_closes_a_different_final_as_conflict() {
    let f = Fixture::new();
    f.write_current_profile(
        "portable/profiles/base.yaml",
        "id: base\nresources:\n  copied:\n    type: file\n    properties:\n      kind: file\n      operation: copy\n      source:\n        store: files\n        path: source\n      target: ~/.copy-target\n",
    );
    let old_fingerprint = format!("sha256:{:x}", Sha256::digest(b"old\n"));
    let new_fingerprint = format!("sha256:{:x}", Sha256::digest(b"content\n"));
    let old_known = f.known_copy(".copy-target", b"old\n");
    let old_effect = old_known["effect"].clone();
    let final_effect = json!({
        "kind": "file_copy",
        "source_path": f.path("store/source"),
        "target_path": f.path("home/.copy-target"),
        "content_fingerprint": new_fingerprint
    });
    f.state(
        json!({"base/copied": old_known}),
        json!({
            "id": "uncertain-copy-replace",
            "desired_hash": format!("sha256:{}", "a".repeat(64)),
            "actions": {"a1": {
                "kind": "replace_copy",
                "resource_id": "base/copied",
                "target_path": f.path("home/.copy-target"),
                "source_path": f.path("store/source"),
                "content_fingerprint": new_fingerprint,
                "temporary_path": f.path("home/.loadout-copy-a1"),
                "old_effect": old_effect,
                "final_effect": final_effect,
                "precondition": {"target": "expected_copy", "content_fingerprint": old_fingerprint},
                "postcondition": {"target": "expected_copy", "content_fingerprint": new_fingerprint},
                "temporary_staged": false,
                "publication_attempted": false,
                "status": "running"
            }}
        }),
    );
    fs::write(f.path("home/.copy-target"), b"different\n").unwrap();

    expect(
        f.command()
            .args(["apply", "--yes", "--config", "../portable/config.yaml"])
            .output()
            .unwrap(),
        2,
        &["blocked plan", "conflict: base/copied"],
    );
    assert_eq!(
        fs::read(f.path("home/.copy-target")).unwrap(),
        b"different\n"
    );
    let state =
        serde_json::from_slice::<Value>(&fs::read(f.path("state/loadout/state.json")).unwrap())
            .unwrap();
    assert_eq!(state["resources"]["base/copied"], old_known);
    assert!(state["active_operation"].is_null());
}

#[cfg(target_os = "macos")]
#[test]
fn copy_lifecycle_commands_render_typed_actions_and_apply_on_apfs() {
    let f = Fixture::new();
    f.write_current_profile(
        "portable/profiles/base.yaml",
        "id: base\nresources:\n  copied:\n    type: file\n    properties:\n      kind: file\n      operation: copy\n      source:\n        store: files\n        path: source\n      target: ~/.copy-target\n",
    );

    expect(
        f.run(&["validate", "--config", "../portable/config.yaml"]),
        0,
        &["valid profile: base"],
    );
    expect(
        f.run(&["plan", "--config", "../portable/config.yaml"]),
        0,
        &["executable", "create_copy", "base/copied", "target missing"],
    );
    expect(
        f.run(&[
            "apply",
            "--dry-run",
            "--yes",
            "--config",
            "../portable/config.yaml",
        ]),
        0,
        &["executable", "create_copy", "base/copied", "target missing"],
    );
    expect(
        f.command()
            .args(["apply", "--yes", "--config", "../portable/config.yaml"])
            .output()
            .unwrap(),
        0,
        &["create_copy", "apply completed: 1 committed actions"],
    );
    assert_eq!(fs::read(f.path("home/.copy-target")).unwrap(), b"content\n");
    let state =
        serde_json::from_slice::<Value>(&fs::read(f.path("state/loadout/state.json")).unwrap())
            .unwrap();
    assert_eq!(
        state["resources"],
        json!({"base/copied": f.known_copy(".copy-target", b"content\n")})
    );
    assert!(state["active_operation"].is_null());

    let conflict = Fixture::new();
    conflict.write_current_profile(
        "portable/profiles/base.yaml",
        "id: base\nresources:\n  copied:\n    type: file\n    properties:\n      kind: file\n      operation: copy\n      source:\n        store: files\n        path: source\n      target: ~/target\n",
    );
    conflict.write("home/target", "unmanaged");
    expect(
        conflict.run(&["plan", "--config", "../portable/config.yaml"]),
        2,
        &["blocked", "conflict", "base/copied", "OtherRegularFile"],
    );
}

#[test]
fn copy_schema_rejection_precedes_target_observation_or_lifecycle_mutation() {
    let f = Fixture::new();
    f.write(
        "portable/profiles/base.yaml",
        "schema_version: 1\nid: base\nresources: {}\n",
    );
    fs::remove_file(f.path("store/source")).unwrap();
    expect(
        f.command()
            .args(["apply", "--yes", "--config", "../portable/config.yaml"])
            .output()
            .unwrap(),
        2,
        &["schema_version"],
    );
    assert!(fs::symlink_metadata(f.path("home/target")).is_err());
    assert!(!f.path("state/loadout/state.json").exists());

    let state_fixture = Fixture::new();
    state_fixture.write_current_profile(
        "portable/profiles/base.yaml",
        "id: base\nresources:\n  copied:\n    type: file\n    properties:\n      kind: file\n      operation: copy\n      source:\n        store: files\n        path: source\n      target: ~/.copy-target\n",
    );
    state_fixture.write(
        "state/loadout/state.json",
        "{\"schema_version\":1,\"resources\":{},\"active_operation\":null}",
    );
    expect(
        state_fixture.run(&["plan", "--config", "../portable/config.yaml"]),
        2,
        &["state"],
    );
    assert!(fs::symlink_metadata(state_fixture.path("home/.copy-target")).is_err());
}

#[cfg(target_os = "linux")]
#[test]
fn copy_declarations_render_in_read_only_queries() {
    let f = Fixture::new();
    f.write_current_profile(
        "portable/profiles/base.yaml",
        "id: base\nresources:\n  copied:\n    type: file\n    properties:\n      kind: file\n      operation: copy\n      source:\n        store: files\n        path: source\n      target: ~/.copy-target\n",
    );

    expect(
        f.run(&["plan", "--config", "../portable/config.yaml"]),
        0,
        &["executable plan"],
    );
    expect(
        f.run(&["resource", "list", "--config", "../portable/config.yaml"]),
        0,
        &[
            "Desired resources for base: 1",
            "base/copied: file copy:",
            "operation copy",
        ],
    );

    f.state(
        json!({}),
        json!({
            "id":"copy-rendering-operation",
            "desired_hash":format!("sha256:{}", "a".repeat(64)),
            "actions": {
                "a1": {
                    "kind":"create_link",
                    "resource_id":"base/pending",
                    "target_path":f.path("home/pending"),
                    "precondition":{"target":"missing"},
                    "postcondition":{"target":"expected_link","link_target":f.path("store/source")},
                    "status":"pending",
                }
            }
        }),
    );
    expect(
        f.run(&["status", "--config", "../portable/config.yaml"]),
        0,
        &[
            "desired_only",
            "desired_target_observation",
            "missing",
            "active_operation: copy-rendering-operation",
            "a1",
            "pending",
        ],
    );
}

#[path = "support/apply.rs"]
mod apply;

#[cfg(unix)]
#[test]
fn contended_task_apply_never_prompts_saves_approval_or_launches_observe() {
    let interactive_apply = |fixture: &Fixture| {
        let mut command = fixture.command();
        command.args(["apply", "--yes", "--config", "../portable/config.yaml"]);
        let mut terminal = child::Terminal::start(command, &fixture.root, true, true);
        terminal.answer(b"always\n");
        terminal.finish()
    };
    let fixture = Fixture::new();
    let home = fixture.path("home");
    fixture.write_current_profile(
        "portable/profiles/base.yaml",
        &format!(
            "id: base\nresources:\n  job:\n    type: task\n    properties:\n      observe:\n        run: {{ process: {{ executable: /bin/sh, arguments: [-c, 'touch observed; test -f applied'] }} }}\n        working_directory: {0}\n      apply:\n        run: {{ process: {{ executable: /bin/sh, arguments: [-c, 'touch applied'] }} }}\n        working_directory: {0}\n      persistent: true\n",
            home.display()
        ),
    );
    fs::create_dir_all(fixture.path("state/loadout")).unwrap();
    let mut witness = StateLockWitness::hold(&fixture.path("state/loadout/state.lock"));
    let before = fixture.snapshot();
    let args = [
        "apply",
        "--yes",
        "--allow-observe",
        "--config",
        "../portable/config.yaml",
    ];
    expect(fixture.run(&args), 1, &["state lock is already held"]);
    assert_eq!(fixture.snapshot(), before);
    assert!(!home.join("observed").exists());

    let (interactive, prompt) = interactive_apply(&fixture);
    assert_eq!(interactive.status.code(), Some(1));
    assert!(!prompt.contains("Allow observations?"), "{prompt}");
    assert_eq!(fixture.snapshot(), before);
    let runtime = fixture.path("config/loadout/loadout.yaml");
    assert!(!runtime.exists());

    witness.release();
    let (applied, prompt) = interactive_apply(&fixture);
    expect(applied, 0, &["apply completed: 1"]);
    assert!(prompt.contains("Allow observations?"), "{prompt}");
    assert!(fs::read_to_string(runtime).unwrap().contains("base/job"));
    assert!(home.join("observed").is_file());
    assert!(home.join("applied").is_file());
}
