use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use super::{MachinePaths, args::MigrationCommand, run_migration_with_confirmation};
use crate::domain::paths::ResolvedPath;
use crate::state::repository::new_operation_id;
use crate::test_support::{forbid_mutation, forbid_target_inspection};

struct Fixture {
    root: PathBuf,
    machine: MachinePaths,
}

impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "loadout-migrate-eight-{}",
            new_operation_id().as_str()
        ));
        fs::create_dir(&root).unwrap();
        let root = ResolvedPath::from_platform_canonicalized(fs::canonicalize(root).unwrap())
            .unwrap()
            .into_path_buf();
        for directory in ["home", "home/work", "runtime", "profiles", "store"] {
            fs::create_dir(root.join(directory)).unwrap();
        }
        fs::write(root.join("config.yaml"), "schema_version: 2\nprofile_discovery: { paths: [profiles] }\nstores: { fixture: { type: local, properties: { path: store } } }\n").unwrap();
        fs::write(
            root.join("runtime/loadout.yaml"),
            "schema_version: 1\nconfig: config.yaml\n",
        )
        .unwrap();
        fs::write(root.join("home/target"), "unmanaged target").unwrap();
        fs::write(root.join("store/kept"), "unmodified store").unwrap();
        let machine = MachinePaths {
            home: ResolvedPath::new(root.join("home")).unwrap(),
            runtime_directory: ResolvedPath::new(root.join("runtime")).unwrap(),
            state_directory: ResolvedPath::new(root.join("state")).unwrap(),
        };
        Self { root, machine }
    }

    fn profile(&self, id: &str, source: &str) {
        fs::write(
            self.root.join("profiles").join(format!("{id}.yaml")),
            source,
        )
        .unwrap();
    }

    fn state(&self, generation: u32) {
        fs::create_dir(self.root.join("state")).unwrap();
        fs::write(
            self.root.join("state/state.json"),
            format!("{{ \"schema_version\": {generation}, \"resources\": {{}}, \"active_operation\": null, \"manual_resolutions\": [], \"applied_lifecycle_topology\": {{\"current\": [], \"historical\": []}} }}\n"),
        ).unwrap();
    }

    fn run(&self) -> (u8, String, String) {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let _no_targets = forbid_target_inspection();
        let status = run_migration_with_confirmation(
            MigrationCommand {
                config: self.root.join("config.yaml").into_os_string(),
                target_schema: 8,
                yes: true,
            },
            &self.machine,
            &mut std::io::empty(),
            false,
            &mut stdout,
            &mut stderr,
        )
        .unwrap();
        (
            status,
            String::from_utf8(stdout).unwrap(),
            String::from_utf8(stderr).unwrap(),
        )
    }

    fn snapshot(&self) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
        fn read(root: &Path, directory: &Path, result: &mut BTreeMap<PathBuf, Option<Vec<u8>>>) {
            for entry in fs::read_dir(directory).unwrap() {
                let entry = entry.unwrap();
                let path = entry.path();
                let relative = path.strip_prefix(root).unwrap().to_path_buf();
                if entry.file_type().unwrap().is_dir() {
                    result.insert(relative, None);
                    read(root, &path, result);
                } else {
                    result.insert(relative, Some(fs::read(&path).unwrap()));
                }
            }
        }
        let mut result = BTreeMap::new();
        read(&self.root, &self.root, &mut result);
        result
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.root).unwrap();
    }
}

const OLD: &str = "schema_version: 5\nid: old\nstages: { early: { after: [] }, late: { after: [early] } }\nresources: {}\n";
const TREE: &str = "# existing schema 8 bytes\nschema_version: 8\nid: tree\nresources:\n  copy:\n    type: file\n    properties: { kind: directory, operation: copy, source: { store: fixture, path: absent-source }, target: ~/target }\n";
const PARAMETER_TREE: &str = "schema_version: 8\nid: tree\nparameters: { kind: string, operation: string }\nresources:\n  copy:\n    type: file\n    properties: { kind: { parameter: kind }, operation: { parameter: operation }, source: { store: fixture, path: absent-source }, target: ~/target }\n";
const BIND_TREE: &str = "schema_version: 8\nid: root\nincludes: [{ id: tree, with: { kind: directory, operation: copy } }]\nresources: {}\n";

#[test]
fn candidate_migrate_yes_edits_only_the_root_schema_version() {
    for (old, new) in [("7", "8"), ("+7", "+8"), ("0x7", "0x8")] {
        let fixture = Fixture::new();
        let task = "\
# 日本語
id: task
resources:
  job:
    type: task
    properties:
      observe:
        run:
          shell:
            executable: /bin/sh
            arguments: [-c]
            command: |
              schema_version: 7
              echo unchanged
        working_directory: ~/work
      apply:
        run: { process: { executable: /bin/apply, arguments: [] } }
        working_directory: ~/work
      persistent: true
";
        fixture.profile("task", &format!("{task}schema_version: {old} # version\n"));
        let (status, output, error) = fixture.run();
        assert_eq!(status, 0, "{output}{error}");
        assert_eq!(
            fs::read_to_string(fixture.root.join("profiles/task.yaml")).unwrap(),
            format!("{task}schema_version: {new} # version\n")
        );
    }
}

#[test]
fn candidate_migrate_yes_replaces_the_root_schema_version_alias() {
    let task = "\
# 日本語
id: task
resources:
  job:
    type: task
    properties:
      observe:
        run: { process: { executable: /bin/check, arguments: [] } }
        working_directory: ~/work
        timeout_seconds: &seconds 7
      apply:
        run: { process: { executable: /bin/apply, arguments: [] } }
        working_directory: ~/work
        timeout_seconds: *seconds
      persistent: true
";
    for (key, line_ending) in [
        ("schema_version:", "\n"),
        ("? \"schema_version\"\n:", "\r\n"),
    ] {
        let fixture = Fixture::new();
        let profile =
            |value| format!("{task}{key} {value} # バージョン\n").replace('\n', line_ending);
        fixture.profile("task", &profile("*seconds"));
        let (status, output, error) = fixture.run();
        assert_eq!(status, 0, "{output}{error}");
        assert_eq!(
            fs::read_to_string(fixture.root.join("profiles/task.yaml")).unwrap(),
            profile("8")
        );
    }
}

#[test]
fn candidate_migration_binds_task_paths_without_observing_targets() {
    for kind in ["missing", "file", "directory"] {
        let fixture = Fixture::new();
        fixture.profile("tree", TREE);
        let target = fixture.root.join("home/target");
        if kind != "file" {
            fs::remove_file(&target).unwrap();
        }
        if kind == "directory" {
            fs::create_dir(&target).unwrap();
        }
        fixture.profile("task", "\
schema_version: 7
id: task
resources:
  job:
    type: task
    properties:
      observe:
        run: { script: { source: { store: fixture, path: absent-script }, helpers: [], interpreter: { executable: /bin/sh, arguments: [] }, arguments: [] } }
        working_directory: ~/target
      apply:
        run: { process: { executable: /bin/apply, arguments: [] } }
        working_directory: ~/target
      persistent: true
");
        let mut before = fixture.snapshot();
        let (status, output, error) = fixture.run();
        assert_eq!(status, 0, "{kind}: {output}{error}");
        let mut after = fixture.snapshot();
        let profile = Path::new("profiles/task.yaml");
        let old = String::from_utf8(before.remove(profile).unwrap().unwrap()).unwrap();
        let new = String::from_utf8(after.remove(profile).unwrap().unwrap()).unwrap();
        assert_eq!(
            new,
            old.replacen("schema_version: 7", "schema_version: 8", 1)
        );
        assert_eq!(after, before);
    }
}

#[test]
fn candidate_migrate_yes_advances_five_while_retaining_schema_eight_and_absent_state() {
    for present in [false, true] {
        let fixture = Fixture::new();
        fixture.profile("old", "schema_version: 5\nid: old\nincludes: [{ id: child, with: { slot: configured } }]\nresources: {}\n");
        fixture.profile("child", "schema_version: 5\nid: child\nparameters: { slot: string }\nstages: { early: { after: [] }, late: { after: [early] } }\nresources: {}\n");
        fixture.profile("tree", TREE);
        if present {
            fixture.state(8);
        }
        let mut before = fixture.snapshot();
        let (status, output, error) = fixture.run();
        assert_eq!(status, 0, "{error}");
        assert!(output.contains("5 -> 6 -> 7 -> 8"), "{output}");
        let mut after = fixture.snapshot();
        let old = after
            .remove(Path::new("profiles/old.yaml"))
            .unwrap()
            .unwrap();
        let child = after
            .remove(Path::new("profiles/child.yaml"))
            .unwrap()
            .unwrap();
        before.remove(Path::new("profiles/old.yaml")).unwrap();
        before.remove(Path::new("profiles/child.yaml")).unwrap();
        assert_eq!(after, before);
        let old: serde_yaml::Value = serde_yaml::from_slice(&old).unwrap();
        assert_eq!(old["schema_version"].as_u64(), Some(8));
        assert_eq!(old["stages"]["late"]["after"][0].as_str(), Some("early"));
        let child: serde_yaml::Value = serde_yaml::from_slice(&child).unwrap();
        assert_eq!(child["schema_version"].as_u64(), Some(8));
        assert!(child.get("stages").is_none());
    }
}

#[test]
fn candidate_migrate_yes_rejects_literal_and_bound_directory_copy_with_schema_seven_state() {
    for parameterized in [false, true] {
        let fixture = Fixture::new();
        fixture.state(7);
        fixture.profile("old", OLD);
        if parameterized {
            fixture.profile("root", BIND_TREE);
            fixture.profile("tree", PARAMETER_TREE);
        } else {
            fixture.profile("tree", TREE);
        }
        let before = fixture.snapshot();
        let _no_writes = forbid_mutation();
        let (status, output, error) = fixture.run();
        assert_eq!(status, 1, "{output}{error}");
        if parameterized {
            assert!(
                error.contains("profile bindings are not compatible with older state")
                    && error.contains("directory resources support only operation: link"),
                "{error}"
            );
        } else {
            assert!(error.contains("directory/copy is not supported"), "{error}");
        }
        assert!(output.is_empty());
        assert_eq!(fixture.snapshot(), before);
    }
}

#[test]
fn candidate_migrate_yes_does_not_promote_a_legacy_directory_copy_binding() {
    for present in [false, true] {
        let fixture = Fixture::new();
        if present {
            fixture.state(8);
        }
        fixture.profile(
            "unrelated",
            "schema_version: 8\nid: unrelated\nresources: {}\n",
        );
        let root = BIND_TREE
            .replace("schema_version: 8", "schema_version: 7")
            .replace("includes: [", "includes: [{ id: unrelated }, ");
        fixture.profile("root", &root);
        fixture.profile(
            "tree",
            &PARAMETER_TREE.replace("schema_version: 8", "schema_version: 7"),
        );
        let before = fixture.snapshot();
        {
            let _no_writes = forbid_mutation();
            let (status, output, error) = fixture.run();
            assert_eq!(status, 1, "{output}{error}");
            assert!(error.contains("legacy profile bindings"), "{error}");
            assert_eq!(fixture.snapshot(), before);
        }
        fixture.profile(
            "root",
            &root.replace("schema_version: 7", "schema_version: 8"),
        );
        let (status, output, error) = fixture.run();
        assert_eq!(status, 0, "{output}{error}");
        assert_eq!(
            fs::read(fixture.root.join("profiles/tree.yaml")).unwrap(),
            PARAMETER_TREE.as_bytes()
        );
    }
}

#[test]
fn candidate_migrate_yes_checks_bound_task_properties_before_any_write() {
    let fixture = Fixture::new();
    fixture.state(7);
    fixture.profile("old", OLD);
    #[cfg(unix)]
    let process = "{ executable: /bin/sh, arguments: ['-c', 'echo ran > task-executed'] }";
    #[cfg(windows)]
    let process = "{ executable: cmd.exe, arguments: ['/c', 'echo ran > task-executed'] }";
    fixture.profile("task", &format!("schema_version: 7\nid: task\nparameters: {{ key: string }}\nresources:\n  work:\n    type: task\n    properties:\n      effect_key: {{ parameter: key }}\n      observe: {{ working_directory: ~/work, run: {{ process: {process} }} }}\n      apply: {{ working_directory: ~/work, run: {{ process: {process} }} }}\n      persistent: true\n"));
    let profile =
        "schema_version: 7\nid: root\nincludes: [{ id: task, with: { key: '' } }]\nresources: {}\n";
    fixture.profile("root", profile);
    let before = fixture.snapshot();
    {
        let _no_writes = forbid_mutation();
        let (status, output, error) = fixture.run();
        assert_eq!(status, 1, "{output}{error}");
        assert!(
            error.contains("effect_key must contain 1 to 256 characters"),
            "{error}"
        );
        assert!(output.is_empty());
        assert_eq!(fixture.snapshot(), before);
    }
    fixture.profile("root", &profile.replace("key: ''", "key: fixture:value"));
    let (status, output, error) = fixture.run();
    assert_eq!(status, 0, "{output}{error}");
    assert!(!fixture.root.join("home/work/task-executed").exists());
    for path in [
        "home/target",
        "store/kept",
        "config.yaml",
        "runtime/loadout.yaml",
    ] {
        assert_eq!(
            fs::read(fixture.root.join(path)).unwrap(),
            *before[Path::new(path)].as_ref().unwrap()
        );
    }
    for id in ["old", "root", "task"] {
        let path = fixture.root.join("profiles").join(format!("{id}.yaml"));
        let profile: serde_yaml::Value = serde_yaml::from_slice(&fs::read(path).unwrap()).unwrap();
        assert_eq!(profile["schema_version"].as_u64(), Some(8));
    }
}
