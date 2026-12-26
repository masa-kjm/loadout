//! Compiled file adoption and subsequent lifecycle on native Unix filesystems.

#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;

#[allow(dead_code)]
#[path = "support/child.rs"]
mod child;

const PROFILE: &str = "portable/profiles/base.yaml";
const STATE: &str = "state/loadout/state.json";
const LOCK: &str = "state/loadout/state.lock";
const PROMPT: &str = "Adopt these resources? [y/N] ";
const IDS: [&str; 4] = ["base/first", "base/second", "base/third", "base/fourth"];

struct Fixture {
    root: PathBuf,
}

#[derive(Debug, Eq, PartialEq)]
enum Entry {
    Directory,
    Bytes(Vec<u8>),
    Link(PathBuf),
}

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "loadout-adopt-files-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        let root = fs::canonicalize(root).unwrap();
        let fixture = Self { root };
        for path in ["home", "cwd", "config", "state", "store/tree/empty"] {
            fs::create_dir_all(fixture.path(path)).unwrap();
        }
        fixture.write(
            "portable/config.yaml",
            "schema_version: 2\ndefault_profile: base\nprofile_discovery: { paths: [profiles] }\nstores: { files: { type: local, properties: { path: ../store } } }\n",
        );
        fixture.write(
            "portable/profiles/other.yaml",
            "schema_version: 10\nid: other\nresources: {}\n",
        );
        fixture.write("store/tree/data", "tree data\n");
        fixture.write("store/plain", "plain data\n");
        fixture
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.root.join(relative)
    }

    fn write(&self, relative: &str, text: &str) {
        let path = self.path(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn profile(&self, resources: &[String]) {
        let text = if resources.is_empty() {
            "schema_version: 10\nid: base\nresources: {}\n".into()
        } else {
            format!(
                "schema_version: 10\nid: base\nresources:\n{}",
                resources.join("")
            )
        };
        self.write(PROFILE, &text);
    }

    fn binary(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_loadout"));
        command
            .current_dir(self.path("cwd"))
            .env("HOME", self.path("home"))
            .env("XDG_CONFIG_HOME", self.path("config"))
            .env("XDG_STATE_HOME", self.path("state"));
        command
    }

    fn command(&self, subcommand: &str, args: &[&str]) -> Command {
        let mut command = self.binary();
        command
            .args([subcommand, "--config", "../portable/config.yaml"])
            .args(args);
        command
    }

    fn run(&self, subcommand: &str, args: &[&str]) -> Output {
        child::run(self.command(subcommand, args), &self.root)
    }

    fn terminal(&self, args: &[&str]) -> child::Terminal {
        child::Terminal::start(self.command("adopt", args), &self.root, true, true)
    }

    fn snapshot(&self) -> BTreeMap<PathBuf, Entry> {
        fn visit(path: &Path, entries: &mut BTreeMap<PathBuf, Entry>) {
            let kind = fs::symlink_metadata(path).unwrap().file_type();
            let entry = if kind.is_symlink() {
                Entry::Link(fs::read_link(path).unwrap())
            } else if kind.is_dir() {
                for child in fs::read_dir(path).unwrap() {
                    visit(&child.unwrap().path(), entries);
                }
                Entry::Directory
            } else {
                Entry::Bytes(fs::read(path).unwrap())
            };
            entries.insert(path.to_owned(), entry);
        }
        let mut entries = BTreeMap::new();
        for root in ["home", "store", "portable", "config"] {
            visit(&self.path(root), &mut entries);
        }
        entries
    }

    fn state(&self) -> Value {
        serde_json::from_slice(&fs::read(self.path(STATE)).unwrap()).unwrap()
    }

    fn write_mixed(&self) -> Vec<String> {
        let resources = vec![
            file("first", "file", "link", "plain", "linked", None),
            file("second", "file", "copy", "plain", "copied", Some("first")),
            file(
                "third",
                "directory",
                "link",
                "tree",
                "directory",
                Some("second"),
            ),
            file(
                "fourth",
                "directory",
                "copy",
                "tree",
                "copied-tree",
                Some("third"),
            ),
        ];
        self.profile(&resources);
        symlink(self.path("store/plain"), self.path("home/linked")).unwrap();
        fs::copy(self.path("store/plain"), self.path("home/copied")).unwrap();
        symlink(self.path("store/tree"), self.path("home/directory")).unwrap();
        fs::create_dir_all(self.path("home/copied-tree/empty")).unwrap();
        fs::copy(
            self.path("store/tree/data"),
            self.path("home/copied-tree/data"),
        )
        .unwrap();
        resources
    }
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "requires a disposable nodev APFS fixture"
)]
fn switching_the_default_config_only_invalidates_implicit_adoption() {
    for explicit in [false, true] {
        let fixture = Fixture::new();
        fixture.profile(&[file("first", "file", "copy", "plain", "copied", None)]);
        fs::copy(fixture.path("store/plain"), fixture.path("home/copied")).unwrap();
        fixture.write(
            "portable/other.yaml",
            "schema_version: 2\ndefault_profile: other\nprofile_discovery: {paths: [profiles]}\nstores: {}\n",
        );
        let mut initial = fixture.binary();
        initial.args(["config", "use", "../portable/config.yaml", "--yes"]);
        assert_status(&child::run(initial, &fixture.root), 0, "");
        let mut command = fixture.binary();
        command.arg("adopt");
        if explicit {
            command.args(["--config", "../portable/config.yaml"]);
        }
        command.arg("base/first");
        let mut terminal = child::Terminal::start(command, &fixture.root, true, true);
        terminal.wait_for_prompt(PROMPT);
        let mut switch = fixture.binary();
        switch.args(["config", "use", "../portable/other.yaml", "--yes"]);
        assert_status(&child::run(switch, &fixture.root), 0, "");
        terminal.answer(b"yes\n");
        let (output, transcript) = terminal.finish();
        if explicit {
            assert_status(&output, 0, &transcript);
            assert!(fixture.state()["resources"].get("base/first").is_some());
        } else {
            assert_status(&output, 2, &transcript);
            assert!(transcript.contains("environment configuration selection changed"));
            assert!(!fixture.path(STATE).exists());
            let mut plan = fixture.binary();
            plan.args(["plan", "--format", "json"]);
            let output = child::run(plan, &fixture.root);
            assert_status(&output, 0, "");
            let report: Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(report["actions"], serde_json::json!([]));
        }
        assert_eq!(
            fs::read(fixture.path("home/copied")).unwrap(),
            b"plain data\n"
        );
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.root).unwrap();
    }
}

fn file(
    resource: &str,
    kind: &str,
    operation: &str,
    source: &str,
    target: &str,
    after: Option<&str>,
) -> String {
    let depends = after.map_or_else(String::new, |id| format!("    depends_on: [{id}]\n"));
    format!(
        "  {resource}:\n    type: file\n{depends}    properties: {{ kind: {kind}, operation: {operation}, source: {{ store: files, path: {source} }}, target: ~/{target} }}\n"
    )
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "run with TMPDIR on an unsupported filesystem, such as tmpfs"]
fn adoption_rejects_an_unavailable_native_claim_primitive() {
    let fixture = Fixture::new();
    fixture.profile(&[file("first", "file", "copy", "plain", "copied", None)]);
    fs::copy(fixture.path("store/plain"), fixture.path("home/copied")).unwrap();
    let before = fixture.snapshot();
    let (output, transcript) = fixture.terminal(&["base/first"]).finish();
    assert_eq!(output.status.code(), Some(2), "{transcript}");
    assert!(transcript.contains("unproved path claim"), "{transcript}");
    assert!(!fixture.path(STATE).exists());
    assert!(fixture.path(LOCK).is_file());
    assert_eq!(fixture.snapshot(), before);
}

fn assert_status(output: &Output, expected: i32, transcript: &str) {
    assert_eq!(
        output.status.code(),
        Some(expected),
        "stdout={}\nstderr={}\nterminal={transcript}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

fn present(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

#[test]
fn apply_requires_pending_state_directory_entries_to_be_durable() {
    const MARKER: &str = ".loadout-state-directory-pending";
    const RECORD: &[u8] = b"loadout.state-directory-pending.v1\n";

    let fixture = Fixture::new();
    fixture.profile(&[file("first", "file", "copy", "plain", "copied", None)]);
    fs::create_dir(fixture.path("state/loadout")).unwrap();
    let parent_marker = fixture.path("state").join(MARKER);
    let state_marker = fixture.path("state/loadout").join(MARKER);
    fs::write(&parent_marker, b"invalid pending record").unwrap();
    fs::write(&state_marker, RECORD).unwrap();

    let blocked = fixture.run("apply", &["--yes"]);
    assert!(!blocked.status.success());
    assert!(
        String::from_utf8_lossy(&blocked.stderr).contains("invalid pending state directory marker"),
        "{blocked:?}"
    );
    for untouched in ["home/copied", STATE, LOCK] {
        assert!(!fixture.path(untouched).exists());
    }
    assert_eq!(fs::read(&parent_marker).unwrap(), b"invalid pending record");
    assert_eq!(fs::read(&state_marker).unwrap(), RECORD);

    fs::write(&parent_marker, RECORD).unwrap();
    assert_status(&fixture.run("plan", &[]), 0, "");
    assert!(parent_marker.exists());
    assert!(state_marker.exists());
    assert!(!fixture.path(LOCK).exists());

    assert_status(&fixture.run("apply", &["--yes"]), 0, "");
    assert!(!parent_marker.exists());
    assert!(!state_marker.exists());
    assert_eq!(
        fs::read(fixture.path("home/copied")).unwrap(),
        b"plain data\n"
    );
    let state = fixture.state();
    assert!(state["resources"].get("base/first").is_some());
    assert!(state["active_operation"].is_null());
}

#[test]
fn terminal_and_arguments_gate_adoption_before_locking() {
    let fixture = Fixture::new();
    fixture.write_mixed();
    let before = fixture.snapshot();
    for (stdin, stderr) in [(false, true), (true, false), (false, false)] {
        let terminal =
            child::Terminal::start(fixture.command("adopt", &IDS), &fixture.root, stdin, stderr);
        let (output, transcript) = terminal.finish();
        assert_status(&output, 2, &transcript);
        let messages = transcript + &String::from_utf8_lossy(&output.stderr);
        assert!(
            messages.contains("both standard input and standard error must be terminals"),
            "{messages}"
        );
    }
    for args in [
        vec![],
        vec!["--yes", IDS[0]],
        vec!["--root", "other", IDS[0]],
    ] {
        let (output, transcript) = fixture.terminal(&args).finish();
        assert_status(&output, 2, &transcript);
        assert!(!transcript.contains(PROMPT), "{transcript}");
    }
    assert!(!present(&fixture.path(LOCK)));
    assert!(!present(&fixture.path(STATE)));
    assert_eq!(fixture.snapshot(), before);
    for args in [
        vec![IDS[0], IDS[0]],
        vec![IDS[0], "other/file"],
        vec!["base/missing"],
    ] {
        let (output, transcript) = fixture.terminal(&args).finish();
        assert_status(&output, 2, &transcript);
        assert!(!transcript.contains(PROMPT), "{transcript}");
    }
    assert!(!present(&fixture.path(STATE)));
    assert_eq!(fixture.snapshot(), before);
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "requires a disposable nodev APFS fixture"
)]
fn mixed_file_rows_adopt_exactly_and_follow_reverse_recorded_stale_order() {
    let fixture = Fixture::new();
    let mut resources = fixture.write_mixed();
    let before = fixture.snapshot();

    for subcommand in ["plan", "apply"] {
        let args = if subcommand == "apply" {
            &["--yes"][..]
        } else {
            &[][..]
        };
        assert_status(&fixture.run(subcommand, args), 2, "");
        assert!(!present(&fixture.path(STATE)));
        assert_eq!(fixture.snapshot(), before);
    }

    let mut adoption = fixture.terminal(&[IDS[3], IDS[2], IDS[0], IDS[1]]);
    adoption.wait_for_prompt(PROMPT);
    assert_eq!(fixture.snapshot(), before);
    adoption.answer(b"y\n");
    let (output, transcript) = adoption.finish();
    assert_status(&output, 0, &transcript);
    assert_eq!(fixture.snapshot(), before);
    let rendered = String::from_utf8(output.stdout).unwrap();
    for description in [
        "base/first | file link",
        "base/second | file copy",
        "base/third | directory link",
        "base/fourth | directory copy",
        "add current dependency base/third -> base/fourth",
        "Subsequent lifecycle operations may update or remove them",
    ] {
        assert!(rendered.contains(description), "{rendered}");
    }
    let state = fixture.state();
    assert_eq!(state["schema_version"], 10);
    assert!(state["active_operation"].is_null());
    assert_eq!(state["resources"].as_object().unwrap().len(), 4);
    assert_eq!(
        state["applied_lifecycle_topology"]["current"]
            .as_array()
            .unwrap()
            .len(),
        3
    );

    let (retry, transcript) = fixture.terminal(&[IDS[0]]).finish();
    assert_status(&retry, 2, &transcript);
    assert!(transcript.contains("already Known"), "{transcript}");
    assert_eq!(fixture.state(), state);

    let noops = fixture.run("plan", &["--verbose"]);
    assert_status(&noops, 0, "");
    let noops = String::from_utf8(noops.stdout).unwrap();
    for id in IDS {
        assert!(noops.contains(&format!("noop {id}")), "{noops}");
    }

    fixture.write("home/copied", "drift\n");
    assert_status(&fixture.run("plan", &[]), 2, "");
    assert_eq!(fixture.state(), state);
    fixture.write("home/copied", "plain data\n");

    resources.push(file("unselected", "file", "copy", "plain", "new", None));
    fixture.profile(&resources);
    fixture.write("home/new", "plain data\n");
    assert_status(&fixture.run("plan", &[]), 2, "");
    assert_status(&fixture.run("apply", &["--yes"]), 2, "");
    assert_eq!(fixture.state(), state);

    fixture.profile(&[]);
    let removal = fixture.run("apply", &["--yes", "--verbose"]);
    assert_status(&removal, 0, "");
    let rendered = String::from_utf8(removal.stdout).unwrap();
    let positions: Vec<_> = [
        "remove_directory_copy base/fourth",
        "remove_directory_link base/third",
        "remove_copy base/second",
        "remove_link base/first",
    ]
    .iter()
    .map(|action| {
        rendered
            .find(action)
            .unwrap_or_else(|| panic!("{action}: {rendered}"))
    })
    .collect();
    assert!(
        positions.windows(2).all(|pair| pair[0] < pair[1]),
        "{rendered}"
    );
    assert_eq!(fs::read_dir(fixture.path("home")).unwrap().count(), 1);
    assert_eq!(
        fs::read_to_string(fixture.path("home/new")).unwrap(),
        "plain data\n"
    );
    let state = fixture.state();
    assert_eq!(state["resources"].as_object().unwrap().len(), 0);
    assert!(state["active_operation"].is_null());
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "requires a disposable nodev APFS fixture"
)]
fn missing_wrong_and_unsafe_targets_reject_without_partial_known() {
    for bad in ["linked", "copied", "directory", "copied-tree"] {
        let fixture = Fixture::new();
        fixture.write_mixed();
        match bad {
            "linked" => {
                fs::remove_file(fixture.path("home/linked")).unwrap();
                symlink(fixture.path("store/tree/data"), fixture.path("home/linked")).unwrap();
            }
            "copied" => fixture.write("home/copied", "mismatch\n"),
            "directory" => {
                fs::remove_file(fixture.path("home/directory")).unwrap();
                fs::create_dir(fixture.path("home/directory")).unwrap();
            }
            "copied-tree" => fixture.write("home/copied-tree/extra", "extra entry\n"),
            _ => unreachable!(),
        }
        let before = fixture.snapshot();
        let (output, transcript) = fixture.terminal(&IDS).finish();
        assert_status(&output, 2, &transcript);
        assert!(!transcript.contains(PROMPT), "{transcript}");
        assert_eq!(fixture.snapshot(), before);
        assert!(!present(&fixture.path(STATE)));
    }

    let fixture = Fixture::new();
    fixture.profile(&[file(
        "indirect",
        "file",
        "copy",
        "plain",
        "alias/file",
        None,
    )]);
    fixture.write("home/real/file", "plain data\n");
    symlink(fixture.path("home/real"), fixture.path("home/alias")).unwrap();
    let before = fixture.snapshot();
    let (output, transcript) = fixture.terminal(&["base/indirect"]).finish();
    assert_status(&output, 2, &transcript);
    assert!(!transcript.contains(PROMPT), "{transcript}");
    assert_eq!(fixture.snapshot(), before);
    assert!(!present(&fixture.path(STATE)));
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "requires a disposable nodev APFS fixture"
)]
fn competing_unselected_and_stale_claims_block_an_exact_match() {
    let fixture = Fixture::new();
    let selected = file("selected", "file", "copy", "plain", "selected", None);
    let competing = file("competing", "file", "copy", "plain", "competing", None);
    fixture.profile(&[selected.clone(), competing]);
    fs::copy(fixture.path("store/plain"), fixture.path("home/selected")).unwrap();
    fs::hard_link(
        fixture.path("home/selected"),
        fixture.path("home/competing"),
    )
    .unwrap();
    let before = fixture.snapshot();
    let (output, transcript) = fixture.terminal(&["base/selected"]).finish();
    assert_status(&output, 2, &transcript);
    assert!(
        transcript.contains("overlapping or unproved path claim"),
        "{transcript}"
    );
    assert_eq!(fixture.snapshot(), before);
    assert!(!present(&fixture.path(STATE)));

    let fixture = Fixture::new();
    fixture.profile(&[file("stale", "file", "copy", "plain", "selected", None)]);
    assert_status(&fixture.run("apply", &["--yes"]), 0, "");
    fixture.profile(&[selected]);
    let before = fixture.snapshot();
    let state = fixture.state();
    let (output, transcript) = fixture.terminal(&["base/selected"]).finish();
    assert_status(&output, 2, &transcript);
    assert!(
        transcript.contains("overlapping or unproved path claim"),
        "{transcript}"
    );
    assert_eq!(fixture.snapshot(), before);
    assert_eq!(fixture.state(), state);
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "requires a disposable nodev APFS fixture"
)]
fn update_after_prompt_rejection_and_later_copy_replacement() {
    let fixture = Fixture::new();
    fixture.profile(&[file("selected", "file", "copy", "plain", "selected", None)]);
    fixture.write("home/selected", "plain data\n");
    let before = fixture.snapshot();

    for reply in [b"n\n".as_slice(), b"\x04".as_slice()] {
        let mut terminal = fixture.terminal(&["base/selected"]);
        terminal.wait_for_prompt(PROMPT);
        terminal.answer(reply);
        let (output, transcript) = terminal.finish();
        assert_status(&output, 2, &transcript);
        assert!(
            transcript.contains("confirmation not granted"),
            "{transcript}"
        );
        assert_eq!(fixture.snapshot(), before);
        assert!(!present(&fixture.path(STATE)));
    }

    let mut terminal = fixture.terminal(&["base/selected"]);
    terminal.wait_for_prompt(PROMPT);
    fixture.write("home/selected", "changed while confirming\n");
    let changed = fixture.snapshot();
    terminal.answer(b"y\n");
    let (output, transcript) = terminal.finish();
    assert_status(&output, 2, &transcript);
    assert_eq!(fixture.snapshot(), changed);
    assert!(!present(&fixture.path(STATE)));

    fixture.write("home/selected", "plain data\n");
    let mut terminal = fixture.terminal(&["base/selected"]);
    terminal.wait_for_prompt(PROMPT);
    terminal.answer(b"y\n");
    let (output, transcript) = terminal.finish();
    assert_status(&output, 0, &transcript);
    fixture.write("store/plain", "new source data\n");
    let applied = fixture.run("apply", &["--yes"]);
    assert_status(&applied, 0, "");
    assert_eq!(
        fs::read_to_string(fixture.path("home/selected")).unwrap(),
        "new source data\n"
    );
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "requires a disposable nodev APFS fixture"
)]
fn locked_batch_rechecks_the_known_prerequisite_after_confirmation() {
    let fixture = Fixture::new();
    let prerequisite = file("first", "file", "copy", "plain", "first", None);
    fixture.profile(std::slice::from_ref(&prerequisite));
    assert_status(&fixture.run("apply", &["--yes"]), 0, "");
    fixture.profile(&[
        prerequisite,
        file("second", "file", "copy", "plain", "second", Some("first")),
    ]);
    fixture.write("home/second", "plain data\n");
    let state = fixture.state();

    let mut terminal = fixture.terminal(&["base/second"]);
    terminal.wait_for_prompt(PROMPT);
    let (output, contended) = fixture.terminal(&["base/second"]).finish();
    assert_status(&output, 2, &contended);
    assert!(
        contended.contains("state lock is already held"),
        "{contended}"
    );
    assert_eq!(fixture.state(), state);

    fixture.write("home/first", "prerequisite drift\n");
    let changed = fixture.snapshot();
    terminal.answer(b"y\n");
    let (output, transcript) = terminal.finish();
    assert_status(&output, 2, &transcript);
    assert!(transcript.contains("base/first"), "{transcript}");
    assert_eq!(fixture.snapshot(), changed);
    assert_eq!(fixture.state(), state);
}
