#[path = "support/child.rs"]
mod child;
#[path = "../src/schema_generation.rs"]
mod schema_generation;

use schema_generation::CURRENT_MANAGED_GENERATION;

use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::atomic::{AtomicU64, Ordering},
};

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
}

impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "loadout-cli-migration-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        let root = normal_existing_path(root);
        for directory in ["cwd", "home", "portable/profiles", "state/loadout"] {
            fs::create_dir_all(root.join(directory)).unwrap();
        }
        fs::write(
            root.join("portable/config.yaml"),
            "schema_version: 2\ndefault_profile: base\nprofile_discovery:\n  paths: [profiles]\nstores: {}\n",
        )
        .unwrap();
        fs::write(
            root.join("portable/profiles/base.yaml"),
            "schema_version: 4\nid: base\nresources: {}\n",
        )
        .unwrap();
        fs::write(
            root.join("state/loadout/state.json"),
            "{\"schema_version\":4,\"resources\":{},\"active_operation\":null}",
        )
        .unwrap();
        fs::write(root.join("home/managed-target"), "unchanged").unwrap();
        Self { root }
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_loadout"));
        command
            .current_dir(self.root.join("cwd"))
            .env("HOME", self.root.join("home"))
            .env("USERPROFILE", self.root.join("home"))
            .env("XDG_CONFIG_HOME", self.root.join("runtime-config"))
            .env("XDG_STATE_HOME", self.root.join("state"))
            .env("APPDATA", self.root.join("runtime-config"))
            .env("LOCALAPPDATA", self.root.join("state"));
        command
    }

    fn run(&self, arguments: &[&str]) -> Output {
        let mut command = self.command();
        command.args(arguments);
        child::run(command, &self.root)
    }

    fn snapshot(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        let mut snapshot = BTreeMap::new();
        snapshot_into(&self.root, &self.root, &mut snapshot);
        snapshot
    }

    fn profile(&self, name: &str, generation: u32) {
        fs::write(
            self.root
                .join("portable/profiles")
                .join(format!("{name}.yaml")),
            format!("schema_version: {generation}\nid: {name}\nresources: {{}}\n"),
        )
        .unwrap();
    }

    fn state(&self, generation: u32) {
        let value = match generation {
            3 | 4 => format!(
                "{{\"schema_version\":{generation},\"resources\":{{}},\"active_operation\":null}}"
            ),
            5 => "{\"schema_version\":5,\"resources\":{},\"applied_lifecycle_topology\":{\"current\":[],\"historical\":[]},\"active_operation\":null}".to_owned(),
            6 => "{\"schema_version\":6,\"resources\":{},\"applied_lifecycle_topology\":{\"current\":[],\"historical\":[]},\"active_operation\":null}".to_owned(),
            7..=10 => format!(
                "{{\"schema_version\":{generation},\"resources\":{{}},\"applied_lifecycle_topology\":{{\"current\":[],\"historical\":[]}},\"active_operation\":null,\"manual_resolutions\":[]}}"
            ),
            _ => panic!("unsupported fixture generation"),
        };
        fs::write(self.root.join("state/loadout/state.json"), value).unwrap();
    }
}

fn current_profile(body: &str) -> String {
    format!("schema_version: {CURRENT_MANAGED_GENERATION}\n{body}")
}

fn current_operation(mut operation: serde_json::Value) -> serde_json::Value {
    if CURRENT_MANAGED_GENERATION >= 8 {
        operation["schema_version"] = serde_json::json!(CURRENT_MANAGED_GENERATION);
    }
    operation
}

fn snapshot_into(root: &Path, path: &Path, snapshot: &mut BTreeMap<PathBuf, Vec<u8>>) {
    let metadata = fs::symlink_metadata(path).unwrap();
    let relative = path.strip_prefix(root).unwrap().to_path_buf();
    #[cfg(windows)]
    let is_link = {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & 0x400 != 0
    };
    #[cfg(not(windows))]
    let is_link = metadata.file_type().is_symlink();
    if is_link {
        let target = fs::read_link(path).unwrap();
        let mut entry = b"link\0".to_vec();
        entry.extend_from_slice(target.as_os_str().as_encoded_bytes());
        snapshot.insert(relative, entry);
    } else if metadata.is_dir() {
        snapshot.insert(relative, b"directory".to_vec());
        for entry in fs::read_dir(path).unwrap() {
            snapshot_into(root, &entry.unwrap().path(), snapshot);
        }
    } else {
        snapshot.insert(relative, fs::read(path).unwrap());
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

#[test]
fn presentation_lists_full_write_set_and_noninteractive_decline_changes_nothing() {
    let fixture = Fixture::new();
    fixture.state(3);
    fixture.profile("base", 3);
    fixture.profile("middle", 4);
    fixture.profile("current", 5);
    let before = fixture.snapshot();
    let output = fixture.run(&["migrate", "--config", "../portable/config.yaml"]);
    let report = text(&output);
    assert_eq!(output.status.code(), Some(2), "{report}");
    assert!(report.contains("migration: state and profiles"), "{report}");
    assert!(report.contains("documents: 4"), "{report}");
    for start in [3, 4, 5] {
        let route = (start..=CURRENT_MANAGED_GENERATION)
            .map(|version| version.to_string())
            .collect::<Vec<_>>()
            .join(" -> ");
        assert!(
            report.contains(&format!("route: {route}; write: yes")),
            "{report}"
        );
    }
    assert!(report.contains("write set: 4 document(s)"), "{report}");
    assert!(
        report.contains("normal commands after migration: available"),
        "{report}"
    );
    assert!(
        report.contains("resource IDs, effects, and Known ownership do not change"),
        "{report}"
    );
    assert!(report.contains("requires --yes"), "{report}");
    assert_eq!(fixture.snapshot(), before);
}

#[test]
fn one_confirmed_command_migrates_state_and_profiles_to_default_generation() {
    let fixture = Fixture::new();
    fixture.state(3);
    fixture.profile("base", 3);
    fixture.profile("middle", 4);
    let target_before = fs::read(fixture.root.join("home/managed-target")).unwrap();
    let mut command = fixture.command();
    command.current_dir(fixture.root.join("portable")).args([
        "migrate",
        "--config",
        "./config.yaml",
        "--yes",
    ]);
    let output = child::run(command, &fixture.root);
    let report = text(&output);
    assert_eq!(output.status.code(), Some(0), "{report}");
    assert!(
        report.contains(&format!(
            "migration completed: schema {CURRENT_MANAGED_GENERATION}; published 3 document(s)"
        )),
        "{report}"
    );
    let state: serde_json::Value =
        serde_json::from_slice(&fs::read(fixture.root.join("state/loadout/state.json")).unwrap())
            .unwrap();
    assert_eq!(state["schema_version"], CURRENT_MANAGED_GENERATION);
    assert_eq!(state["manual_resolutions"], serde_json::json!([]));
    for name in ["base", "middle"] {
        assert!(
            fs::read_to_string(
                fixture
                    .root
                    .join("portable/profiles")
                    .join(format!("{name}.yaml"))
            )
            .unwrap()
            .contains(&format!("schema_version: {CURRENT_MANAGED_GENERATION}"))
        );
    }
    assert_eq!(
        fs::read(fixture.root.join("home/managed-target")).unwrap(),
        target_before
    );
    let before = fixture.snapshot();
    let no_change = fixture.run(&["migrate", "--config", "../portable/config.yaml", "--yes"]);
    assert_eq!(no_change.status.code(), Some(0), "{}", text(&no_change));
    assert!(text(&no_change).contains("published 0 document(s)"));
    assert_eq!(fixture.snapshot(), before);
}

#[test]
fn target_four_warns_then_target_five_completes() {
    let fixture = Fixture::new();
    fixture.state(3);
    fixture.profile("base", 3);
    let output = fixture.run(&[
        "migrate",
        "--config",
        "../portable/config.yaml",
        "--to-schema",
        "4",
        "--yes",
    ]);
    let report = text(&output);
    assert_eq!(output.status.code(), Some(0), "{report}");
    assert!(
        report
            .matches(&format!(
                "schema-{CURRENT_MANAGED_GENERATION}-only readers cannot read older documents"
            ))
            .count()
            >= 2,
        "{report}"
    );
    let state: serde_json::Value =
        serde_json::from_slice(&fs::read(fixture.root.join("state/loadout/state.json")).unwrap())
            .unwrap();
    assert_eq!(state["schema_version"], 4);
    let validate = fixture.run(&["validate", "--config", "../portable/config.yaml"]);
    assert_ne!(validate.status.code(), Some(0));
    let next = fixture.run(&[
        "migrate",
        "--config",
        "../portable/config.yaml",
        "--to-schema",
        "5",
        "--yes",
    ]);
    assert_eq!(next.status.code(), Some(0), "{}", text(&next));
}

#[test]
fn absent_state_stays_absent_and_mixed_profiles_resume() {
    let fixture = Fixture::new();
    fs::remove_file(fixture.root.join("state/loadout/state.json")).unwrap();
    fixture.profile("base", 3);
    fixture.profile("middle", 4);
    fixture.profile("current", 5);
    let current = fs::read(fixture.root.join("portable/profiles/current.yaml")).unwrap();
    let output = fixture.run(&["migrate", "--config", "../portable/config.yaml", "--yes"]);
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
    assert!(!fixture.root.join("state/loadout/state.json").exists());
    assert!(!fixture.root.join("state/loadout/state.lock").exists());
    assert_ne!(
        fs::read(fixture.root.join("portable/profiles/current.yaml")).unwrap(),
        current
    );
    for name in ["base", "middle"] {
        assert!(
            fs::read_to_string(
                fixture
                    .root
                    .join("portable/profiles")
                    .join(format!("{name}.yaml"))
            )
            .unwrap()
            .contains(&format!("schema_version: {CURRENT_MANAGED_GENERATION}"))
        );
    }
}

#[test]
fn old_subcommands_and_unsupported_targets_are_input_errors_without_writes() {
    let fixture = Fixture::new();
    let before = fixture.snapshot();
    let future_generation = (CURRENT_MANAGED_GENERATION + 1).to_string();
    for args in [
        vec![
            "migrate",
            "state",
            "--config",
            "../portable/config.yaml",
            "--yes",
        ],
        vec![
            "migrate",
            "profiles",
            "--config",
            "../portable/config.yaml",
            "--yes",
        ],
        vec![
            "migrate",
            "--config",
            "../portable/config.yaml",
            "--to-schema",
            "3",
            "--yes",
        ],
        vec![
            "migrate",
            "--config",
            "../portable/config.yaml",
            "--to-schema",
            &future_generation,
            "--yes",
        ],
    ] {
        let output = fixture.run(&args);
        assert_eq!(output.status.code(), Some(2), "{}", text(&output));
        assert!(text(&output).contains("loadout migrate") || text(&output).contains("--to-schema"));
        assert_eq!(fixture.snapshot(), before);
    }
}

#[test]
fn target_four_rejects_newer_document_before_writing() {
    let fixture = Fixture::new();
    fixture.profile("new", 5);
    let before = fixture.snapshot();
    let output = fixture.run(&[
        "migrate",
        "--config",
        "../portable/config.yaml",
        "--to-schema",
        "4",
        "--yes",
    ]);
    assert_eq!(output.status.code(), Some(1), "{}", text(&output));
    assert_eq!(fixture.snapshot(), before);
}

#[test]
fn schema_ten_migration_accepts_absent_state_and_compatible_mixed_profiles() {
    for state_generation in [None, Some(9)] {
        let fixture = Fixture::new();
        let profile = fixture.root.join("portable/profiles/base.yaml");
        let state_path = fixture.root.join("state/loadout/state.json");
        let expected_profile = "{ schema_version: 10, id: base, resources: {} } # keep\n";
        fs::write(
            &profile,
            expected_profile.replace("version: 10", "version: 9"),
        )
        .unwrap();
        fixture.profile("ahead", 10);
        let ahead = fixture.root.join("portable/profiles/ahead.yaml");
        let ahead_before = fs::read(&ahead).unwrap();
        let old_state = if let Some(generation) = state_generation {
            fixture.state(generation);
            Some(
                serde_json::from_slice::<serde_json::Value>(&fs::read(&state_path).unwrap())
                    .unwrap(),
            )
        } else {
            fs::remove_file(&state_path).unwrap();
            None
        };

        let output = fixture.run(&["migrate", "--config", "../portable/config.yaml", "--yes"]);
        assert_eq!(output.status.code(), Some(0), "{}", text(&output));
        assert_eq!(fs::read_to_string(profile).unwrap(), expected_profile);
        assert_eq!(fs::read(ahead).unwrap(), ahead_before);
        if let Some(mut old_state) = old_state {
            old_state["schema_version"] = serde_json::json!(10);
            let migrated: serde_json::Value =
                serde_json::from_slice(&fs::read(state_path).unwrap()).unwrap();
            assert_eq!(migrated, old_state);
        } else {
            assert!(!state_path.exists());
            assert!(!fixture.root.join("state/loadout/state.lock").exists());
        }
    }
}

#[test]
fn schema_ten_migration_rejects_active_state_and_incompatible_update_input() {
    let fixture = Fixture::new();
    fixture.state(9);
    fixture.profile("base", 9);
    let state_path = fixture.root.join("state/loadout/state.json");
    let old = fs::read(&state_path).unwrap();
    let mut active: serde_json::Value = serde_json::from_slice(&old).unwrap();
    active["active_operation"] = serde_json::json!({"id": "unfinished"});
    fs::write(&state_path, serde_json::to_vec(&active).unwrap()).unwrap();
    let migrate = || fixture.run(&["migrate", "--config", "../portable/config.yaml", "--yes"]);
    let before = fixture.snapshot();
    let output = migrate();
    assert_ne!(output.status.code(), Some(0), "{}", text(&output));
    assert!(
        text(&output).contains("active operation"),
        "{}",
        text(&output)
    );
    assert_eq!(fixture.snapshot(), before);
    fs::write(&state_path, old).unwrap();

    let profile = fixture.root.join("portable/profiles/base.yaml");
    let task_profile = r#"schema_version: 10
id: base
resources:
  tools:
    type: task
    properties:
      observe:
        run: { process: { executable: never-run-observe, arguments: [] } }
        working_directory: ~/
      apply:
        run: { process: { executable: never-run-apply, arguments: [] } }
        working_directory: ~/
      update:
        run: { process: { executable: never-run-update, arguments: [] } }
        working_directory: ~/
      persistent: true
"#;
    fs::write(&profile, task_profile).unwrap();
    let before = fixture.snapshot();
    let output = migrate();
    assert_ne!(output.status.code(), Some(0), "{}", text(&output));
    assert!(
        text(&output).contains("task properties.update requires profile schema 10"),
        "{}",
        text(&output)
    );
    assert_eq!(fixture.snapshot(), before);

    fs::remove_file(state_path).unwrap();
    fs::write(
        profile,
        task_profile.replace(
            "executable: never-run-update, arguments: []",
            "executable: never-run-update, arguments: [{ parameter: missing }]",
        ),
    )
    .unwrap();
    let before = fixture.snapshot();
    let output = migrate();
    assert_ne!(output.status.code(), Some(0), "{}", text(&output));
    assert!(text(&output).contains("missing"), "{}", text(&output));
    assert_eq!(fixture.snapshot(), before);
}

#[test]
fn schema_five_state_with_recorded_topology_rejects_before_publication() {
    let fixture = Fixture::new();
    fixture.state(5);
    fixture.profile("base", 5);
    let state_path = fixture.root.join("state/loadout/state.json");
    let source = fs::read_to_string(&state_path).unwrap();
    fs::write(
        &state_path,
        source.replace("\"current\":[]", "\"current\":[{}]"),
    )
    .unwrap();
    let before = fixture.snapshot();
    let output = fixture.run(&["migrate", "--config", "../portable/config.yaml", "--yes"]);
    assert_eq!(output.status.code(), Some(1), "{}", text(&output));
    assert!(text(&output).contains("applied_lifecycle_topology.current"));
    assert!(text(&output).contains("applied_lifecycle_topology.historical"));
    assert!(text(&output).contains("schema-5 Loadout binary"));
    assert!(text(&output).contains("then retry migration"));
    assert_eq!(fixture.snapshot(), before);
}

#[test]
fn bound_source_path_escape_rejects_the_complete_inventory_before_publication() {
    let fixture = Fixture::new();
    fixture.state(5);
    fs::create_dir(fixture.root.join("store")).unwrap();
    fs::write(fixture.root.join("store/ok"), "source\n").unwrap();
    fs::write(
        fixture.root.join("portable/config.yaml"),
        "schema_version: 2\ndefault_profile: base\nprofile_discovery:\n  paths: [profiles]\nstores:\n  files:\n    type: local\n    properties: { path: ../store }\n",
    )
    .unwrap();
    fs::write(
        fixture.root.join("portable/profiles/child.yaml"),
        "schema_version: 5\nid: child\nparameters: { bad: string }\nresources:\n  item:\n    type: file\n    properties:\n      kind: file\n      operation: link\n      source: { store: files, path: { parameter: bad } }\n      target: ~/migrated\n",
    )
    .unwrap();
    let parent_path = fixture.root.join("portable/profiles/base.yaml");
    let parent = |binding: &str| {
        format!(
            "schema_version: 5\nid: base\nincludes: [{{ id: child, with: {{ bad: {binding} }} }}]\nresources: {{}}\n"
        )
    };
    fs::write(&parent_path, parent("../escape")).unwrap();

    let before = fixture.snapshot();
    let output = fixture.run(&["migrate", "--config", "../portable/config.yaml", "--yes"]);
    assert_eq!(output.status.code(), Some(1), "{}", text(&output));
    assert!(
        text(&output).contains("invalid source path: ../escape"),
        "{}",
        text(&output)
    );
    assert_eq!(
        fixture.snapshot(),
        before,
        "migration published an invalid inventory"
    );

    fs::write(&parent_path, parent("ok")).unwrap();
    let output = fixture.run(&["migrate", "--config", "../portable/config.yaml", "--yes"]);
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
    let output = fixture.run(&["validate", "--config", "../portable/config.yaml"]);
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
}

#[test]
fn protected_local_store_target_rejects_before_inventory_publication() {
    let fixture = Fixture::new();
    fixture.state(5);
    fs::create_dir(fixture.root.join("home/store")).unwrap();
    fs::write(fixture.root.join("home/store/source"), "source\n").unwrap();
    fs::write(
        fixture.root.join("portable/config.yaml"),
        "schema_version: 2\ndefault_profile: base\nprofile_discovery:\n  paths: [profiles]\nstores:\n  files:\n    type: local\n    properties: { path: ../home/store }\n",
    )
    .unwrap();
    let profile_path = fixture.root.join("portable/profiles/base.yaml");
    let profile = |target: &str| {
        format!(
            "schema_version: 5\nid: base\nresources:\n  item:\n    type: file\n    properties:\n      kind: file\n      operation: link\n      source: {{ store: files, path: source }}\n      target: {target}\n"
        )
    };
    fs::write(&profile_path, profile("~/store/managed")).unwrap();

    let before = fixture.snapshot();
    let output = fixture.run(&["migrate", "--config", "../portable/config.yaml", "--yes"]);
    assert_eq!(output.status.code(), Some(1), "{}", text(&output));
    assert!(
        text(&output).contains("protected local store root"),
        "{}",
        text(&output)
    );
    assert_eq!(
        fixture.snapshot(),
        before,
        "migration published an unsafe inventory"
    );

    fs::write(&profile_path, profile("~/managed")).unwrap();
    let output = fixture.run(&["migrate", "--config", "../portable/config.yaml", "--yes"]);
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
    let output = fixture.run(&["validate", "--config", "../portable/config.yaml"]);
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
}

#[test]
fn presentation_identifies_broadened_order_through_empty_phase_before_confirmation() {
    let fixture = Fixture::new();
    fs::remove_file(fixture.root.join("state/loadout/state.json")).unwrap();
    fs::create_dir(fixture.root.join("store")).unwrap();
    fs::write(
        fixture.root.join("portable/config.yaml"),
        format!(
            "schema_version: 2\ndefault_profile: root\nprofile_discovery:\n  paths: [profiles]\nstores:\n  dotfiles:\n    type: local\n    properties: {{ path: {} }}\n",
            fixture.root.join("store").display()
        ),
    )
    .unwrap();
    let resource = |name: &str, stage: &str| {
        format!(
            "  {name}:\n    type: file\n    stage: {stage}\n    properties:\n      kind: file\n      operation: link\n      source: {{ store: dotfiles, path: {name} }}\n      target: {}\n",
            fixture.root.join("home").join(name).display()
        )
    };
    for (profile, first, second) in [("first", "a", "b"), ("second", "c", "d")] {
        fs::write(
            fixture.root.join("portable/profiles").join(format!("{profile}.yaml")),
            format!(
                "schema_version: 5\nid: {profile}\nparameters: {{ slot: string }}\nstages: {{ a: {{ after: [] }}, b: {{ after: [a] }}, c: {{ after: [b] }} }}\nresources:\n{}{}",
                resource(first, "a"),
                resource(second, "c")
            ),
        )
        .unwrap();
    }
    fs::write(
        fixture.root.join("portable/profiles/base.yaml"),
        "schema_version: 5\nid: root\nincludes: [{ id: first, with: { slot: a } }, { id: second, with: { slot: b } }]\nresources: {}\n",
    )
    .unwrap();
    let before = fixture.snapshot();
    let output = fixture.run(&["migrate", "--config", "../portable/config.yaml"]);
    let report = text(&output);
    assert_eq!(output.status.code(), Some(2), "{report}");
    assert!(report.contains("broadened ordering: root root"), "{report}");
    assert!(report.contains("phase a -> b -> c"), "{report}");
    assert!(report.contains("root/first/a -> root/second/d"), "{report}");
    assert_eq!(fixture.snapshot(), before);
}

#[test]
fn dual_use_stage_profile_rejects_before_any_document_publication() {
    let fixture = Fixture::new();
    fixture.state(5);
    fs::create_dir(fixture.root.join("store")).unwrap();
    fs::write(fixture.root.join("store/item"), "item").unwrap();
    fs::write(
        fixture.root.join("portable/config.yaml"),
        format!(
            "schema_version: 2\ndefault_profile: base\nprofile_discovery:\n  paths: [profiles]\nstores:\n  dotfiles:\n    type: local\n    properties: {{ path: {} }}\n",
            fixture.root.join("store").display()
        ),
    )
    .unwrap();
    fs::write(
        fixture.root.join("portable/profiles/base.yaml"),
        "schema_version: 5\nid: base\nincludes: [{ id: child }]\nresources: {}\n",
    )
    .unwrap();
    fs::write(
        fixture.root.join("portable/profiles/child.yaml"),
        format!(
            "schema_version: 5\nid: child\nstages: {{ early: {{ after: [] }} }}\nresources:\n  item:\n    type: file\n    stage: early\n    properties: {{ kind: file, operation: link, source: {{ store: dotfiles, path: item }}, target: {} }}\n",
            fixture.root.join("home/item").display()
        ),
    )
    .unwrap();
    let before = fixture.snapshot();
    let legacy = fixture.run(&[
        "migrate",
        "--config",
        "../portable/config.yaml",
        "--to-schema",
        "5",
        "--yes",
    ]);
    assert_eq!(legacy.status.code(), Some(0), "{}", text(&legacy));
    assert_eq!(fixture.snapshot(), before);
    let output = fixture.run(&["migrate", "--config", "../portable/config.yaml", "--yes"]);
    let report = text(&output);
    assert_eq!(output.status.code(), Some(1), "{report}");
    for expected in [
        "profile child",
        "stages [early]",
        "root base include path base/child",
        "Create a dedicated root profile",
    ] {
        assert!(report.contains(expected), "{report}");
    }
    assert_eq!(fixture.snapshot(), before);
}

#[cfg(unix)]
#[test]
fn task_cli_requires_observation_permission_and_resolves_uncertainty() {
    let fixture = Fixture::new();
    fixture.state(CURRENT_MANAGED_GENERATION);
    let work = fixture.root.join("home");
    let store = fixture.root.join("store");
    fs::create_dir(&store).unwrap();
    fs::write(store.join("source"), "source").unwrap();
    fs::write(
        fixture.root.join("portable/config.yaml"),
        format!(
            "schema_version: 2\ndefault_profile: base\nprofile_discovery: {{ paths: [profiles] }}\nstores:\n  files:\n    type: local\n    properties: {{ path: {} }}\n",
            store.display()
        ),
    ).unwrap();
    let profile = fixture.root.join("portable/profiles/base.yaml");
    fs::write(
        &profile,
        format!(
            "schema_version: {CURRENT_MANAGED_GENERATION}\nid: base\nresources:\n  item:\n    type: file\n    properties:\n      kind: file\n      operation: link\n      source: {{ store: files, path: source }}\n      target: ~/linked-target\n  job:\n    type: task\n    depends_on: [item]\n    properties:\n      observe:\n        run: {{ process: {{ executable: /bin/sh, arguments: [-c, 'test -f effect'] }} }}\n        working_directory: {0}\n      apply:\n        run: {{ process: {{ executable: /bin/sh, arguments: [-c, 'test -L linked-target || exit 4; touch effect; echo captured-marker; exit 3'] }} }}\n        working_directory: {0}\n      persistent: true\n",
            work.display(),
        ),
    ).unwrap();
    let run = |command, flags: &[&str]| {
        let mut args = vec![command, "--config", "../portable/config.yaml"];
        args.extend_from_slice(flags);
        fixture.run(&args)
    };
    let check =
        |output: Output, code| assert_eq!(output.status.code(), Some(code), "{}", text(&output));
    let before = fixture.snapshot();
    check(run("validate", &[]), 0);
    check(run("plan", &[]), 2);
    let partial = run("status", &[]);
    let report = text(&partial);
    assert!(report.contains("base/item"), "{report}");
    assert!(report.contains("desired_target_observation"), "{report}");
    assert!(
        report.contains("base/job") && report.contains("unobserved"),
        "{report}"
    );
    check(partial, 1);
    check(run("plan", &["--allow-observe"]), 0);
    check(run("apply", &["--dry-run", "--allow-observe"]), 0);
    assert_eq!(fixture.snapshot(), before);
    check(run("apply", &["--yes"]), 2);
    let mut after_denial = before;
    after_denial.insert(PathBuf::from("state/loadout/state.lock"), Vec::new());
    assert_eq!(fixture.snapshot(), after_denial);
    let applied = run("apply", &["--yes", "--allow-observe", "--show-task-output"]);
    assert!(text(&applied).contains("captured-marker"));
    check(applied, 1);
    assert!(work.join("linked-target").is_symlink());
    assert!(work.join("effect").is_file());
    let state_path = fixture.root.join("state/loadout/state.json");
    let active_bytes = fs::read(&state_path).unwrap();
    let state: serde_json::Value = serde_json::from_slice(&active_bytes).unwrap();
    let operation = &state["active_operation"];
    let operation_id = operation["id"].as_str().unwrap();
    let (action_id, action) = operation["actions"]
        .as_object()
        .unwrap()
        .iter()
        .find(|(_, action)| action["kind"] == "run_task")
        .unwrap();
    assert_eq!(action["status"], "uncertain");
    let before_recovery = fixture.snapshot();
    let partial = run("status", &["--verbose"]);
    let report = text(&partial);
    for expected in [
        "base/item",
        "recorded_and_expected",
        "base/job",
        "unobserved",
        operation_id,
        "uncertain",
    ] {
        assert!(report.contains(expected), "{report}");
    }
    check(partial, 1);
    let partial = run("status", &["--format", "json"]);
    assert_eq!(partial.status.code(), Some(1), "{}", text(&partial));
    let report: serde_json::Value = serde_json::from_slice(&partial.stdout).unwrap();
    assert_eq!(report["active_operation"]["operation_id"], operation_id);
    let actions = report["active_operation"]["actions"].as_array().unwrap();
    assert_eq!(actions.len(), 2);
    assert_eq!(actions[0]["resource_id"], "base/item");
    assert_eq!(actions[0]["status"], "succeeded");
    assert_eq!(
        actions[0]["target_path"]["display"],
        work.join("linked-target").display().to_string()
    );
    assert_eq!(actions[1]["action_id"], action_id.as_str());
    assert_eq!(actions[1]["status"], "uncertain");
    assert!(actions[1].get("target_path").is_none());
    check(run("apply", &["--yes"]), 2);
    assert_eq!(fixture.snapshot(), before_recovery);
    check(fixture.run(&["resolve", operation_id, action_id]), 0);
    assert_eq!(fs::read(&state_path).unwrap(), active_bytes);
    let artifact = action["artifact"]["path"].as_str().unwrap();
    fs::remove_dir_all(fixture.root.join("state/loadout").join(artifact)).unwrap();
    let missing = fixture.run(&["resolve", operation_id, action_id]);
    assert!(text(&missing).contains("missing"));
    check(missing, 0);
    check(
        fixture.run(&[
            "resolve",
            operation_id,
            action_id,
            "--as",
            "applied",
            "--yes",
        ]),
        2,
    );
    assert_eq!(fs::read(&state_path).unwrap(), active_bytes);
    check(
        fixture.run(&[
            "resolve",
            operation_id,
            action_id,
            "--as",
            "forget-known",
            "--yes",
        ]),
        0,
    );
    check(run("plan", &["--allow-observe"]), 2);
    let closed = fs::read(&state_path).unwrap();
    let closed_state: serde_json::Value = serde_json::from_slice(&closed).unwrap();
    for (snapshot, field) in [
        ("operation_after", "status"),
        ("operation_before", "schedule"),
        ("operation_before", "graph"),
        ("topology_before", "current"),
        ("delta", "add_current_direct"),
    ] {
        let mut tampered = closed_state.clone();
        let audit = &mut tampered["manual_resolutions"][0];
        match field {
            "status" => {
                audit["resolution_context"][snapshot]["actions"][action_id][field] =
                    serde_json::json!("succeeded")
            }
            "schedule" => audit["resolution_context"][snapshot][field] = serde_json::json!([]),
            "graph" => {
                audit["resolution_context"][snapshot][field]["direct_edges"] = serde_json::json!([])
            }
            "current" => audit["resolution_context"][snapshot][field] = serde_json::json!([{}]),
            _ => {
                audit["topology_delta"][field] = serde_json::json!([{"from":"base/item", "to":"base/job", "origin":"depends_on"}])
            }
        }
        fs::write(&state_path, serde_json::to_vec(&tampered).unwrap()).unwrap();
        let invalid = fixture.snapshot();
        check(run("apply", &["--yes", "--allow-observe"]), 1);
        assert_eq!(fixture.snapshot(), invalid);
    }
    fs::write(&state_path, closed).unwrap();
    fs::remove_file(work.join("effect")).unwrap();
    check(run("plan", &["--allow-observe"]), 0);
    let source = fs::read_to_string(&profile).unwrap();
    fs::write(&profile, source.replace("exit 3", "exit 0")).unwrap();
    let successful = run("apply", &["--yes", "--allow-observe"]);
    assert!(!text(&successful).contains("captured-marker"));
    check(successful, 0);
    check(fixture.run(&["diff"]), 1);
    let diff = fixture.run(&["diff", "--allow-observe", "--verbose"]);
    assert!(text(&diff).contains("satisfied"));
    check(diff, 0);
    let known = fixture.run(&["resource", "show", "--known", "base/job"]);
    assert!(text(&known).contains("origin: execution"));
    check(known, 0);
    fs::write(&profile, source.split_once("  job:\n").unwrap().0).unwrap();
    check(run("apply", &["--yes", "--allow-observe"]), 0);
    let released: serde_json::Value =
        serde_json::from_slice(&fs::read(state_path).unwrap()).unwrap();
    assert!(released["resources"].get("base/job").is_none());
    assert!(work.join("effect").is_file());
}

#[test]
fn schema_seven_task_profile_passes_schema_seven_migration_validation() {
    let fixture = Fixture::new();
    fixture.state(7);
    fs::write(
        fixture.root.join("portable/profiles/base.yaml"),
        "schema_version: 7\nid: base\nresources:\n  job:\n    type: task\n    properties:\n      observe:\n        run: { process: { executable: /bin/check, arguments: [] } }\n        working_directory: ~/\n      apply:\n        run: { process: { executable: /bin/apply, arguments: [] } }\n        working_directory: ~/\n      persistent: true\n",
    ).unwrap();
    let output = fixture.run(&[
        "migrate",
        "--config",
        "../portable/config.yaml",
        "--to-schema",
        "7",
        "--yes",
    ]);
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
    let state: serde_json::Value =
        serde_json::from_slice(&fs::read(fixture.root.join("state/loadout/state.json")).unwrap())
            .unwrap();
    assert_eq!(state["schema_version"], 7);
    assert_eq!(
        fs::read(fixture.root.join("home/managed-target")).unwrap(),
        b"unchanged"
    );
}

#[test]
fn schema_five_and_seven_task_inventory_migrates_without_task_execution() {
    let fixture = Fixture::new();
    fixture.state(7);
    fixture.profile("base", 5);
    fs::write(
        fixture.root.join("portable/profiles/task.yaml"),
        "schema_version: 7\nid: task\nresources:\n  job:\n    type: task\n    properties:\n      observe:\n        run: { process: { executable: /bin/check, arguments: [] } }\n        working_directory: ~/\n      apply:\n        run: { process: { executable: /bin/apply, arguments: [] } }\n        working_directory: ~/\n      persistent: true\n",
    ).unwrap();
    let output = fixture.run(&[
        "migrate",
        "--config",
        "../portable/config.yaml",
        "--to-schema",
        "7",
        "--yes",
    ]);
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
    assert!(
        fs::read_to_string(fixture.root.join("portable/profiles/base.yaml"))
            .unwrap()
            .contains("schema_version: 7")
    );
    assert_eq!(
        fs::read(fixture.root.join("home/managed-target")).unwrap(),
        b"unchanged"
    );
}

#[test]
fn task_state_rejects_before_recovery_or_new_operation() {
    let fixture = Fixture::new();
    fixture.state(CURRENT_MANAGED_GENERATION);
    fixture.profile("base", CURRENT_MANAGED_GENERATION);
    let state_path = fixture.root.join("state/loadout/state.json");
    let mut state: serde_json::Value =
        serde_json::from_slice(&fs::read(&state_path).unwrap()).unwrap();
    state["resources"]["base/job"] = serde_json::json!({
        "definition_hash": "sha256:0000000000000000000000000000000000000000000000000000000000000000",
        "effect": {"kind": "task"}
    });
    fs::write(&state_path, serde_json::to_vec(&state).unwrap()).unwrap();
    let before = fixture.snapshot();
    for arguments in [
        vec!["plan", "--config", "../portable/config.yaml"],
        vec!["status", "--config", "../portable/config.yaml"],
        vec!["apply", "--config", "../portable/config.yaml", "--yes"],
        vec!["diff"],
    ] {
        let output = fixture.run(&arguments);
        assert_ne!(output.status.code(), Some(0), "{}", text(&output));
        assert_eq!(fixture.snapshot(), before);
    }
    let validate = fixture.run(&["validate", "--config", "../portable/config.yaml"]);
    assert_eq!(validate.status.code(), Some(0), "{}", text(&validate));
    assert_eq!(fixture.snapshot(), before);
}

#[test]
fn six_to_seven_keeps_file_known_and_nonempty_topology_without_target_mutation() {
    let fixture = Fixture::new();
    fixture.state(CURRENT_MANAGED_GENERATION);
    fs::create_dir(fixture.root.join("store")).unwrap();
    fs::write(fixture.root.join("store/source"), "source").unwrap();
    fs::write(
        fixture.root.join("portable/config.yaml"),
        format!(
            "schema_version: 2\ndefault_profile: base\nprofile_discovery:\n  paths: [profiles]\nstores:\n  files:\n    type: local\n    properties: {{ path: {} }}\n",
            fixture.root.join("store").display()
        ),
    )
    .unwrap();
    fs::write(
        fixture.root.join("portable/profiles/base.yaml"),
        current_profile("id: base\nstages: { build: { after: [] } }\nresources:\n  item:\n    stage: build\n    type: file\n    properties:\n      kind: file\n      operation: link\n      source: { store: files, path: source }\n      target: ~/linked-target\n"),
    )
    .unwrap();
    let setup = fixture.run(&["apply", "--config", "../portable/config.yaml", "--yes"]);
    assert_eq!(setup.status.code(), Some(0), "{}", text(&setup));
    let state_path = fixture.root.join("state/loadout/state.json");
    let mut old: serde_json::Value =
        serde_json::from_slice(&fs::read(&state_path).unwrap()).unwrap();
    assert!(
        !old["applied_lifecycle_topology"]["current"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    old["schema_version"] = serde_json::json!(6);
    old.as_object_mut().unwrap().remove("manual_resolutions");
    let expected_resources = old["resources"].clone();
    let expected_topology = old["applied_lifecycle_topology"].clone();
    fs::write(&state_path, serde_json::to_vec(&old).unwrap()).unwrap();
    let profile_path = fixture.root.join("portable/profiles/base.yaml");
    fs::write(
        &profile_path,
        fs::read_to_string(&profile_path).unwrap().replacen(
            &format!("schema_version: {CURRENT_MANAGED_GENERATION}"),
            "schema_version: 6",
            1,
        ),
    )
    .unwrap();
    let target_before = fs::read_link(fixture.root.join("home/linked-target")).unwrap();
    let store_before = fs::read(fixture.root.join("store/source")).unwrap();

    let output = fixture.run(&[
        "migrate",
        "--config",
        "../portable/config.yaml",
        "--to-schema",
        "7",
        "--yes",
    ]);
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
    let migrated: serde_json::Value =
        serde_json::from_slice(&fs::read(&state_path).unwrap()).unwrap();
    assert_eq!(migrated["schema_version"], 7);
    assert_eq!(migrated["manual_resolutions"], serde_json::json!([]));
    assert_eq!(migrated["resources"], expected_resources);
    assert_eq!(migrated["applied_lifecycle_topology"], expected_topology);
    assert_eq!(
        fs::read_link(fixture.root.join("home/linked-target")).unwrap(),
        target_before
    );
    assert_eq!(
        fs::read(fixture.root.join("store/source")).unwrap(),
        store_before
    );
}

#[test]
fn six_to_seven_rejects_active_operation_before_any_publication() {
    let fixture = Fixture::new();
    fixture.state(6);
    fixture.profile("base", 6);
    let state_path = fixture.root.join("state/loadout/state.json");
    let mut state: serde_json::Value =
        serde_json::from_slice(&fs::read(&state_path).unwrap()).unwrap();
    state["active_operation"] = serde_json::json!({"id": "unfinished"});
    fs::write(&state_path, serde_json::to_vec(&state).unwrap()).unwrap();
    let before = fixture.snapshot();

    let output = fixture.run(&[
        "migrate",
        "--config",
        "../portable/config.yaml",
        "--to-schema",
        "7",
        "--yes",
    ]);
    assert_ne!(output.status.code(), Some(0), "{}", text(&output));
    assert!(text(&output).contains("active operation"));
    assert_eq!(fixture.snapshot(), before);
}

#[test]
fn task_state_observes_and_recovers_only_valid_records() {
    for task_field in ["known", "action", "manual_resolution"] {
        let fixture = Fixture::new();
        fixture.state(CURRENT_MANAGED_GENERATION);
        fixture.profile("base", CURRENT_MANAGED_GENERATION);
        let state_path = fixture.root.join("state/loadout/state.json");
        let mut state: serde_json::Value =
            serde_json::from_slice(&fs::read(&state_path).unwrap()).unwrap();
        if task_field == "known" || task_field == "action" {
            let working_directory = fixture.root.to_str().unwrap();
            let observe = serde_json::json!({
                "run": {"process": {"executable": fixture.root.join("unused-observe").to_str().unwrap(), "arguments": []}},
                "working_directory": working_directory,
                "inherit_env": [], "stdin": "closed", "timeout_seconds": 15
            });
            let apply = serde_json::json!({
                "execution": {
                    "run": {"process": {"executable": fixture.root.join("unused-apply").to_str().unwrap(), "arguments": []}},
                    "working_directory": working_directory,
                    "inherit_env": [], "stdin": "closed"
                }
            });
            let removal = serde_json::json!({"kind": "persistent"});
            let manifest = serde_json::json!({
                "format": "loadout.task-artifact.v1",
                "observe": observe,
                "apply": apply,
                "removal": removal,
                "files": []
            });
            let canonical = serde_json_canonicalizer::to_vec(&manifest).unwrap();
            let artifact_digest = format!("{:x}", Sha256::digest(&canonical));
            let artifact_path = format!("resources/base/job/sha256-{artifact_digest}");
            let artifact_root = fixture.root.join("state/loadout").join(&artifact_path);
            fs::create_dir_all(artifact_root.join("files")).unwrap();
            fs::write(artifact_root.join("manifest.json"), canonical).unwrap();
            let definition = serde_json::json!({
                "format": "loadout.resolved-task.v1",
                "type": "task",
                "observe": manifest["observe"],
                "apply": manifest["apply"],
                "removal": manifest["removal"]
            });
            let definition_hash = format!(
                "sha256:{:x}",
                Sha256::digest(serde_json_canonicalizer::to_vec(&definition).unwrap())
            );
            let observe_hash = format!(
                "sha256:{:x}",
                Sha256::digest(
                    serde_json_canonicalizer::to_vec(&serde_json::json!({
                        "format": "loadout.task-observe.v1", "observe": manifest["observe"]
                    }))
                    .unwrap()
                )
            );
            let artifact = serde_json::json!({"hash": format!("sha256:{artifact_digest}"), "path": artifact_path});
            if task_field == "known" {
                state["resources"]["base/job"] = serde_json::json!({
                    "definition_hash": definition_hash,
                    "effect": {
                        "kind": "task",
                        "environment_config": fixture.root.join("portable").join("config.yaml").to_str().unwrap(),
                        "observe_hash": observe_hash,
                        "observe": manifest["observe"],
                        "artifact": artifact,
                        "removal": {"kind": "persistent"},
                        "managed_data": {},
                        "origin": "execution"
                    }
                });
            } else {
                let empty_delta = serde_json::json!({
                    "add_current_direct": [], "remove_current_direct": [],
                    "add_historical_direct": [], "remove_historical_direct": [],
                    "add_current_barriers": [], "remove_current_barriers": [],
                    "add_historical_barriers": [], "remove_historical_barriers": [],
                    "advance_current_barriers": [], "advance_historical_barriers": [],
                    "replace_current_barriers": [], "replace_historical_barriers": []
                });
                let environment_config = fixture
                    .root
                    .join("portable")
                    .join("config.yaml")
                    .to_str()
                    .unwrap()
                    .to_owned();
                state["active_operation"] = current_operation(serde_json::json!({
                    "id": "unfinished",
                    "desired_hash": format!("sha256:{}", "0".repeat(64)),
                    "actions": {"base/job": {
                        "kind": "run_task", "resource_id": "base/job",
                        "environment_config": environment_config,
                        "definition_hash": definition_hash,
                        "final_effect": {
                            "kind": "task", "environment_config": environment_config,
                            "observe_hash": observe_hash, "observe": manifest["observe"],
                            "artifact": artifact, "removal": {"kind": "persistent"}
                        },
                        "artifact": artifact,
                        "execution": manifest["apply"]["execution"],
                        "precondition": {"kind": "task_observation", "source": "desired", "result": "unsatisfied"},
                        "postcondition": {"kind": "task_observation", "source": "desired", "result": "satisfied"},
                        "launch_attempted": false, "verified_outcome": null, "status": "pending"
                    }},
                    "schedule": ["base/job"], "skip_reasons": {},
                    "graph": {
                        "actions": [{
                            "id": "base/job", "resource_id": "base/job", "role": "current_create",
                            "topology_authority": {"current": [], "historical": []},
                            "topology_delta": empty_delta
                        }],
                        "direct_edges": [], "barriers": [], "schedule": ["base/job"],
                        "stale_topology_snapshot": {"current": [], "historical": []}
                    }
                }));
            }
        } else {
            state["manual_resolutions"] = serde_json::json!([{"id": "resolution-1"}]);
        }
        fs::write(&state_path, serde_json::to_vec(&state).unwrap()).unwrap();
        let before = fixture.snapshot();
        for (arguments, code) in [
            (
                vec!["plan", "--config", "../portable/config.yaml"],
                if task_field == "manual_resolution" {
                    1
                } else {
                    2
                },
            ),
            (vec!["diff"], if task_field == "action" { 0 } else { 1 }),
        ] {
            let output = fixture.run(&arguments);
            assert_eq!(
                output.status.code(),
                Some(code),
                "{task_field}: {}",
                text(&output)
            );
            assert_eq!(fixture.snapshot(), before);
        }
        let validate = fixture.run(&["validate", "--config", "../portable/config.yaml"]);
        assert_eq!(
            validate.status.code(),
            Some(0),
            "{task_field}: {}",
            text(&validate)
        );
        assert_eq!(fixture.snapshot(), before);
        let applied = fixture.run(&["apply", "--config", "../portable/config.yaml", "--yes"]);
        let expected = match task_field {
            "action" => 0,
            "known" => 2,
            _ => 1,
        };
        assert_eq!(
            applied.status.code(),
            Some(expected),
            "{task_field}: {}",
            text(&applied)
        );
        if task_field == "action" {
            let updated: serde_json::Value =
                serde_json::from_slice(&fs::read(&state_path).unwrap()).unwrap();
            assert!(updated["active_operation"].is_null());
            assert!(updated["resources"].as_object().unwrap().is_empty());
        } else {
            let mut expected = before;
            if task_field == "known" {
                expected.insert(PathBuf::from("state/loadout/state.lock"), Vec::new());
            }
            assert_eq!(fixture.snapshot(), expected);
        }
    }
}

#[test]
fn schema_one_runtime_is_read_without_implicit_promotion() {
    let fixture = Fixture::new();
    fixture.state(CURRENT_MANAGED_GENERATION);
    fixture.profile("base", CURRENT_MANAGED_GENERATION);
    let runtime = fixture.root.join("runtime-config/loadout/loadout.yaml");
    fs::create_dir_all(runtime.parent().unwrap()).unwrap();
    fs::write(
        &runtime,
        format!(
            "schema_version: 1\nconfig_path: {}\n",
            fixture.root.join("portable/config.yaml").display()
        ),
    )
    .unwrap();
    let before = fixture.snapshot();
    for arguments in [vec!["validate"], vec!["plan"]] {
        let output = fixture.run(&arguments);
        assert_eq!(output.status.code(), Some(0), "{}", text(&output));
        assert_eq!(fixture.snapshot(), before);
    }
}

#[test]
fn interrupted_six_to_seven_resumes_from_published_state() {
    let fixture = Fixture::new();
    fixture.state(7);
    fixture.profile("base", 6);
    let state_before = fs::read(fixture.root.join("state/loadout/state.json")).unwrap();
    let target_before = fs::read(fixture.root.join("home/managed-target")).unwrap();

    let output = fixture.run(&[
        "migrate",
        "--config",
        "../portable/config.yaml",
        "--to-schema",
        "7",
        "--yes",
    ]);
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
    assert!(text(&output).contains("published 1 document(s)"));
    assert_eq!(
        fs::read(fixture.root.join("state/loadout/state.json")).unwrap(),
        state_before
    );
    assert!(
        fs::read_to_string(fixture.root.join("portable/profiles/base.yaml"))
            .unwrap()
            .contains("schema_version: 7")
    );
    assert_eq!(
        fs::read(fixture.root.join("home/managed-target")).unwrap(),
        target_before
    );
}

#[test]
fn invalid_runtime_approval_rejects_normal_commands_without_mutation() {
    let fixture = Fixture::new();
    fixture.state(CURRENT_MANAGED_GENERATION);
    fixture.profile("base", CURRENT_MANAGED_GENERATION);
    let runtime = fixture.root.join("runtime-config/loadout/loadout.yaml");
    fs::create_dir_all(runtime.parent().unwrap()).unwrap();
    fs::write(&runtime, "schema_version: 2\ntask_observe_approvals:\n  - environment_config: relative/config.yaml\n    resource_id: base/job\n    observe_hash: sha256:0000000000000000000000000000000000000000000000000000000000000000\n").unwrap();
    let before = fixture.snapshot();
    for arguments in [vec!["validate"], vec!["plan"], vec!["apply", "--yes"]] {
        let output = fixture.run(&arguments);
        assert_ne!(output.status.code(), Some(0), "{}", text(&output));
        assert_eq!(fixture.snapshot(), before);
    }
}

#[cfg(unix)]
#[test]
fn task_script_observes_helpers_from_another_store_without_managed_writes() {
    let fixture = Fixture::new();
    fixture.state(CURRENT_MANAGED_GENERATION);
    fs::create_dir(fixture.root.join("scripts")).unwrap();
    fs::create_dir(fixture.root.join("helpers")).unwrap();
    fs::write(
        fixture.root.join("scripts/check.sh"),
        ". \"${0%/*}/helper.sh\"\nexit \"$result\"\n",
    )
    .unwrap();
    fs::write(fixture.root.join("helpers/helper.sh"), "result=1\n").unwrap();
    fs::write(
        fixture.root.join("portable/config.yaml"),
        "schema_version: 2\ndefault_profile: base\nprofile_discovery: { paths: [profiles] }\nstores:\n  checks: { type: local, properties: { path: ../scripts } }\n  helpers: { type: local, properties: { path: ../helpers } }\n",
    ).unwrap();
    let profile = fixture.root.join("portable/profiles/base.yaml");
    let declaration = |apply_run: &str| {
        format!(
            "schema_version: {CURRENT_MANAGED_GENERATION}\nid: base\nresources:\n  job:\n    type: task\n    properties:\n      observe:\n        run:\n          script:\n            source: {{ store: checks, path: check.sh }}\n            helpers: [{{ store: helpers, path: helper.sh }}]\n            interpreter: {{ executable: /bin/sh, arguments: [] }}\n            arguments: []\n        working_directory: {0}\n      apply:\n        run: {apply_run}\n        working_directory: {0}\n      persistent: true\n",
            fixture.root.join("home").display()
        )
    };
    fs::write(
        &profile,
        declaration("{ process: { executable: /usr/bin/true, arguments: [] } }"),
    )
    .unwrap();
    let check = |command, flags: &[&str], code| {
        let mut args = vec![command, "--config", "../portable/config.yaml"];
        args.extend_from_slice(flags);
        let output = fixture.run(&args);
        assert_eq!(output.status.code(), Some(code), "{}", text(&output));
        text(&output)
    };
    let before = fixture.snapshot();
    check("validate", &[], 0);
    assert!(check("plan", &["--allow-observe"], 0).contains("run_task"));
    assert!(check("status", &["--allow-observe"], 0).contains("unsatisfied"));
    assert_eq!(fixture.snapshot(), before);

    let unsafe_temp = fixture
        .command()
        .env("TMPDIR", fixture.root.join("helpers"))
        .args([
            "plan",
            "--allow-observe",
            "--config",
            "../portable/config.yaml",
        ])
        .output()
        .unwrap();
    assert_eq!(unsafe_temp.status.code(), Some(2), "{}", text(&unsafe_temp));
    assert_eq!(fixture.snapshot(), before);

    let state = fixture.root.join("state/loadout");
    let original_state = fs::read(state.join("state.json")).unwrap();
    assert!(check("apply", &["--allow-observe"], 2).contains("confirmation"));
    assert!(!state.join("resources").exists());
    assert_eq!(fs::read(state.join("state.json")).unwrap(), original_state);

    fs::write(
        &profile,
        declaration("{ process: { executable: /loadout-test-missing-executable, arguments: [] } }"),
    )
    .unwrap();
    let rejected = fixture.snapshot();
    assert!(check("apply", &["--allow-observe", "--yes"], 2).contains("preflight"));
    assert_eq!(fixture.snapshot(), rejected);

    // Apply records a durable bundle path even though preflight read the script from staging.
    fs::write(fixture.root.join("scripts/check.sh"), "test -f effect\n").unwrap();
    fs::write(
        fixture.root.join("scripts/apply.sh"),
        "printf '%s' \"$0\" > effect\n",
    )
    .unwrap();
    fs::write(
        &profile,
        declaration("{ script: { source: { store: checks, path: apply.sh }, helpers: [], interpreter: { executable: /bin/sh, arguments: [] }, arguments: [] } }"),
    ).unwrap();
    check("apply", &["--allow-observe", "--yes"], 0);
    let document: serde_json::Value =
        serde_json::from_slice(&fs::read(state.join("state.json")).unwrap()).unwrap();
    let bundle = document["resources"]["base/job"]["effect"]["artifact"]["path"]
        .as_str()
        .unwrap();
    let durable_script = state.join(bundle).join("files/apply/apply.sh");
    assert_eq!(
        fs::read_to_string(fixture.root.join("home/effect")).unwrap(),
        durable_script.to_str().unwrap(),
    );
}

#[cfg(unix)]
#[test]
fn diff_rejects_a_missing_manual_origin_on_an_unselected_audit_action() {
    let fixture = Fixture::new();
    fixture.state(CURRENT_MANAGED_GENERATION);
    let home = fixture.root.join("home");
    let profile = fixture.root.join("portable/profiles/base.yaml");
    let task = |id, depends_on, observe| {
        format!(
            "  {id}:\n    type: task\n{depends_on}    properties:\n      observe:\n        run: {{ process: {{ executable: /bin/sh, arguments: [-c, '{observe}'] }} }}\n        working_directory: {0}\n      apply:\n        run: {{ process: {{ executable: /bin/sh, arguments: [-c, 'touch {id}-effect; exit 3'] }} }}\n        working_directory: {0}\n      persistent: true\n",
            home.display(),
        )
    };
    let header = format!("schema_version: {CURRENT_MANAGED_GENERATION}\nid: base\nresources:\n");
    let b_observe = "touch observed; test -f b-effect";
    fs::write(&profile, format!("{header}{}", task("b", "", b_observe))).unwrap();
    let state_path = fixture.root.join("state/loadout/state.json");
    let read_state =
        || serde_json::from_slice::<serde_json::Value>(&fs::read(&state_path).unwrap()).unwrap();
    let apply = || {
        let output = fixture.run(&[
            "apply",
            "--yes",
            "--allow-observe",
            "--config",
            "../portable/config.yaml",
        ]);
        assert_eq!(output.status.code(), Some(1), "{}", text(&output));
        read_state()
    };
    let resolve = |state: &serde_json::Value, wanted, choice| {
        let operation = &state["active_operation"];
        let (id, action) = operation["actions"]
            .as_object()
            .unwrap()
            .iter()
            .find(|(_, action)| action["resource_id"] == wanted)
            .unwrap();
        assert_eq!(action["status"], "uncertain");
        let output = fixture.run(&[
            "resolve",
            operation["id"].as_str().unwrap(),
            id,
            "--as",
            choice,
            "--yes",
        ]);
        assert_eq!(output.status.code(), Some(0), "{}", text(&output));
    };

    resolve(&apply(), "base/b", "applied");
    fs::remove_file(home.join("b-effect")).unwrap();
    fs::write(
        &profile,
        format!(
            "{header}{}{}",
            task("a", "", "test -f a-effect"),
            task("b", "    depends_on: [a]\n", b_observe)
        ),
    )
    .unwrap();
    resolve(&apply(), "base/a", "forget-known");

    let mut state = read_state();
    assert!(state["active_operation"].is_null());
    let valid = fixture.run(&["diff", "--allow-observe"]);
    assert_eq!(valid.status.code(), Some(0), "{}", text(&valid));
    fs::remove_file(home.join("observed")).unwrap();

    let context = &mut state["manual_resolutions"][1]["resolution_context"];
    let (id, action) = context["operation_after"]["actions"]
        .as_object()
        .unwrap()
        .iter()
        .find(|(_, action)| action["resource_id"] == "base/b")
        .unwrap();
    assert_eq!(action["status"], "skipped");
    let id = id.clone();
    for snapshot in ["operation_before", "operation_after"] {
        context[snapshot]["actions"][&id]["old_effect"]["resolution_id"] =
            serde_json::json!("missing-origin");
    }
    fs::write(&state_path, serde_json::to_vec(&state).unwrap()).unwrap();
    let before = fixture.snapshot();
    let invalid = fixture.run(&["diff", "--allow-observe"]);
    assert_eq!(invalid.status.code(), Some(1), "{}", text(&invalid));
    assert_eq!(fixture.snapshot(), before);
    assert!(!home.join("observed").exists());
}

#[path = "cli_migration/task_acceptance.rs"]
mod task_acceptance;
