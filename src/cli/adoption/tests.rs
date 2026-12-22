use std::ffi::OsString;
use std::fs;
use std::io::{Cursor, Read};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use super::*;
use crate::domain::paths::ResolvedPath;
use crate::state::repository::{
    MigrationPublicationFault, fail_migration_publication_after_for_test,
    fail_migration_publication_at_for_test,
};
use crate::state::task_document::{TaskLockedDocument, TaskStateDocument};
use serde_json::{Value, json};

static NEXT: AtomicU64 = AtomicU64::new(0);

struct Fixture {
    root: PathBuf,
    machine: MachinePaths,
}

impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "loadout-adoption-cli-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        ));
        for directory in ["home", "state", "portable/profiles", "store"] {
            fs::create_dir_all(root.join(directory)).unwrap();
        }
        let root = root.canonicalize().unwrap();
        let path = |name| ResolvedPath::new(root.join(name)).unwrap();
        let machine = MachinePaths {
            home: path("home"),
            runtime_directory: path("runtime"),
            state_directory: path("state"),
        };
        fs::write(root.join("portable/config.yaml"), concat!(
            "schema_version: 2\ndefault_profile: base\nprofile_discovery: {paths: [profiles]}\n",
            "stores: {files: {type: local, properties: {path: ../store}}}\n",
        )).unwrap();
        fs::write(root.join("store/source"), b"bytes").unwrap();
        fs::write(root.join("home/effect"), b"bytes").unwrap();
        let execution = |script| {
            json!({
                "run": {"process": {"executable": "/bin/sh", "arguments": ["-c", script]}},
                "working_directory": root.join("home"),
                "inherit_env": [],
            })
        };
        let mut observe = execution("printf o >> observed; test -f effect");
        observe["timeout_seconds"] = json!(10);
        let profile = root.join("portable/profiles/base.yaml");
        fs::write(
            profile,
            serde_yaml::to_string(&json!({
                "schema_version": crate::schema_generation::CURRENT_MANAGED_GENERATION,
                "id": "base",
                "resources": {
                    "copy": {"type": "file", "properties": {
                        "kind": "file", "operation": "copy",
                        "source": {"store": "files", "path": "source"}, "target": "~/effect",
                    }},
                    "job": {"type": "task", "depends_on": ["copy"], "properties": {
                        "observe": observe, "apply": execution("touch applied"),
                        "remove": execution("touch removed"),
                    }}
                }
            }))
            .unwrap(),
        )
        .unwrap();
        Self { root, machine }
    }

    fn invoke(&self, input: &mut impl BufRead, allow_observe: bool) -> (u8, String, String) {
        let command = AdoptCommand {
            config: Some(OsString::from(self.root.join("portable/config.yaml"))),
            allow_observe,
            resource_ids: vec!["base/job".into(), "base/copy".into()],
        };
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(&command, &self.machine, input, true, &mut out, &mut err).unwrap();
        (
            code,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    }

    fn state(&self) -> Value {
        serde_json::from_slice(&fs::read(self.root.join("state/state.json")).unwrap()).unwrap()
    }

    fn assert_effect_bytes(&self) {
        assert_eq!(fs::read(self.root.join("home/effect")).unwrap(), b"bytes");
        assert_eq!(fs::read(self.root.join("store/source")).unwrap(), b"bytes");
        assert!(!self.root.join("home/applied").exists());
        assert!(!self.root.join("home/removed").exists());
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.root).unwrap();
    }
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "requires a disposable nodev APFS fixture"
)]
fn publication_faults_report_the_exact_atomic_aftermath() {
    for fault in [
        MigrationPublicationFault::Replace,
        MigrationPublicationFault::TaskDirectoryFlush,
    ] {
        let fixture = Fixture::new();
        let state_path = fixture.root.join("state/state.json");
        let old = TaskStateDocument::load(&fixture.machine.state_directory)
            .unwrap()
            .encode(fixture.machine.state_directory.as_path())
            .unwrap();
        fs::write(&state_path, &old).unwrap();
        let profile_bytes = fs::read(fixture.root.join("portable/profiles/base.yaml")).unwrap();
        let _fault = fail_migration_publication_at_for_test(fault);
        let (code, proposal, error) = fixture.invoke(&mut Cursor::new(b"yes\n"), true);
        assert_eq!(code, 1, "{proposal}\n{error}");
        assert!(proposal.contains("add current dependency base/copy -> base/job"));
        assert!(proposal.contains("declared remove"));
        fixture.assert_effect_bytes();
        assert_eq!(fs::read(fixture.root.join("home/observed")).unwrap(), b"oo");
        assert_eq!(
            fs::read(fixture.root.join("portable/profiles/base.yaml")).unwrap(),
            profile_bytes
        );
        assert!(!fixture.root.join("runtime/loadout.yaml").exists());

        let state = TaskStateDocument::load(&fixture.machine.state_directory).unwrap();
        assert!(state.operation().is_none());
        let locked = TaskLockedDocument::open(fixture.machine.state_directory.clone()).unwrap();
        match fault {
            MigrationPublicationFault::Replace => {
                assert!(
                    error.contains("previous Known and topology remain authoritative"),
                    "{error}"
                );
                assert_eq!(fs::read(&state_path).unwrap(), old);
                assert_eq!(locked.collect_orphan_artifacts().unwrap(), 1);
            }
            MigrationPublicationFault::TaskDirectoryFlush => {
                assert!(
                    error.contains("complete batch, but durability could not be confirmed"),
                    "{error}"
                );
                assert_eq!(fixture.state()["resources"].as_object().unwrap().len(), 2);
                assert_eq!(
                    fixture.state()["resources"]["base/job"]["effect"]["origin"],
                    "adoption"
                );
                assert!(
                    fixture.state()["resources"]["base/job"]["effect"]
                        .get("resolution_id")
                        .is_none()
                );
                assert_eq!(state.topology().unwrap().current_direct().len(), 1);
                assert_eq!(locked.collect_orphan_artifacts().unwrap(), 0);
                drop(locked);
                let (retry, _, reason) = fixture.invoke(&mut Cursor::new(b"yes\n"), true);
                assert_eq!(retry, 2, "{reason}");
                assert!(reason.contains("already Known"), "{reason}");
                assert_eq!(fs::read(fixture.root.join("home/observed")).unwrap(), b"oo");
            }
            MigrationPublicationFault::StateDirectoryParentFlush
            | MigrationPublicationFault::PostPublicationValidation => unreachable!(),
        }
    }
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "requires a disposable nodev APFS fixture"
)]
fn directory_creation_sync_failure_leaves_no_state_and_can_be_retried() {
    for (skip, (ancestor, unflushed)) in [
        ("", "fresh"),
        ("fresh", "fresh/nested"),
        ("fresh/nested", "fresh/nested/state"),
    ]
    .into_iter()
    .enumerate()
    {
        let mut fixture = Fixture::new();
        let directory = fixture.root.join("fresh/nested/state");
        fixture.machine.state_directory = ResolvedPath::new(directory.clone()).unwrap();
        {
            let _fault = fail_migration_publication_after_for_test(
                MigrationPublicationFault::StateDirectoryParentFlush,
                skip,
            );
            let (code, _, error) = fixture.invoke(&mut Cursor::new(b"yes\n"), true);
            assert_eq!(code, 1, "{error}");
            assert!(error.contains("previous Known and topology remain authoritative"));
            let ancestor = if ancestor.is_empty() {
                fixture.root.clone()
            } else {
                fixture.root.join(ancestor)
            };
            assert!(error.contains(&format!(
                "cannot flush state directory ancestor {}:",
                ancestor.display()
            )));
            assert!(!directory.join("state.json").exists());
            assert!(fixture.root.join(unflushed).is_dir());
            assert!(!fixture.root.join("home/observed").exists());
            fixture.assert_effect_bytes();
        }
        let (code, _, error) = fixture.invoke(&mut Cursor::new(b"yes\n"), true);
        assert_eq!(code, 0, "{error}");
        assert!(directory.join("state.json").is_file());
        fixture.assert_effect_bytes();
    }
}

struct BeforeAnswer<F> {
    action: Option<F>,
    input: Cursor<&'static [u8]>,
}

impl<F: FnOnce()> Read for BeforeAnswer<F> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.input.read(buffer)
    }
}

impl<F: FnOnce()> BufRead for BeforeAnswer<F> {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        self.input.fill_buf()
    }

    fn consume(&mut self, amount: usize) {
        self.input.consume(amount);
    }

    fn read_line(&mut self, line: &mut String) -> io::Result<usize> {
        (self.action.take().unwrap())();
        self.input.read_line(line)
    }
}

#[test]
fn permanent_grant_publication_failure_stops_before_observation() {
    let fixture = Fixture::new();
    let mut input = BeforeAnswer {
        action: Some(|| fs::write(fixture.root.join("runtime"), b"external entry").unwrap()),
        input: Cursor::new(b"always\n"),
    };
    let (code, _, error) = fixture.invoke(&mut input, false);
    assert_eq!(code, 1, "{error}");
    assert!(
        error.contains("cannot authorize task observations"),
        "{error}"
    );
    assert!(!fixture.root.join("home/observed").exists());
    assert!(!fixture.root.join("state/state.json").exists());
    assert_eq!(
        fs::read(fixture.root.join("runtime")).unwrap(),
        b"external entry"
    );
    fixture.assert_effect_bytes();
}

#[test]
fn lock_io_and_invalid_state_reject_before_approval_or_observation() {
    for (path, status, reason) in [
        (
            "state/state.lock",
            1,
            "could not acquire the lifecycle lock",
        ),
        ("state/state.json", 2, "adoption rejected"),
    ] {
        let fixture = Fixture::new();
        fs::create_dir(fixture.root.join(path)).unwrap();
        let (code, proposal, error) = fixture.invoke(&mut Cursor::new(b"always\nyes\n"), false);
        assert_eq!(code, status, "{error}");
        assert!(error.contains(reason), "{error}");
        assert!(!error.contains("Allow observations?"));
        assert!(proposal.is_empty());
        assert!(!fixture.root.join("runtime").exists());
        assert!(!fixture.root.join("home/observed").exists());
        assert!(fixture.root.join(path).is_dir());
        fixture.assert_effect_bytes();
    }
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "requires a disposable nodev APFS fixture"
)]
fn artifact_failure_stops_before_state_publication() {
    let fixture = Fixture::new();
    let mut input = BeforeAnswer {
        action: Some(|| {
            fs::write(fixture.root.join("state/resources"), b"external entry").unwrap()
        }),
        input: Cursor::new(b"yes\n"),
    };
    let (code, _, error) = fixture.invoke(&mut input, true);
    assert_eq!(code, 1, "{error}");
    assert!(error.contains("artifact publication failed"), "{error}");
    assert_eq!(fs::read(fixture.root.join("home/observed")).unwrap(), b"o");
    assert!(!fixture.root.join("state/state.json").exists());
    assert_eq!(
        fs::read(fixture.root.join("state/resources")).unwrap(),
        b"external entry"
    );
    fixture.assert_effect_bytes();
}
