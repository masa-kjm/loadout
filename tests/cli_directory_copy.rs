//! Directory Copy acceptance through the compiled Loadout command.

use serde_json::Value;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use serde_json::json;
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::atomic::{AtomicU64, Ordering},
};

#[allow(dead_code)]
#[path = "support/child.rs"]
mod child;

const CONFIG: &str = "../portable/config.yaml";
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
const TARGET: &str = "home/target";
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
const SOURCE: &str = "store/tree";
const PROFILE: &str = "portable/profiles/base.yaml";
const STATE: &str = "state/loadout/state.json";

struct Fixture {
    root: PathBuf,
    binary: PathBuf,
}

fn cargo_binary() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_loadout"))
}

fn cutover_binary() -> PathBuf {
    std::env::var_os("LOADOUT_DIRECTORY_COPY_CUTOVER_BIN").map_or_else(cargo_binary, |path| {
        let path = PathBuf::from(path);
        assert!(path.is_absolute(), "candidate binary path must be absolute");
        path
    })
}

impl Fixture {
    fn new(binary: PathBuf) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "loadout-directory-copy-cli-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        let root = fs::canonicalize(root).unwrap();
        #[cfg(windows)]
        let root = {
            let path = root.to_str().unwrap();
            match path.strip_prefix(r"\\?\UNC\") {
                Some(unc) => PathBuf::from(format!(r"\\{unc}")),
                None => PathBuf::from(path.strip_prefix(r"\\?\").unwrap_or(path)),
            }
        };
        let fixture = Self { root, binary };
        for path in ["home", "cwd", "config", "state", "store/tree/empty"] {
            fs::create_dir_all(fixture.path(path)).unwrap();
        }
        fixture.write("store/tree/data", "original primary bytes\n");
        fixture.write("store/tree/deleted", "will be removed from Source\n");
        fixture.configure_store(true);
        fixture.literal(10);
        fixture
    }

    fn path(&self, path: &str) -> PathBuf {
        self.root.join(path).components().collect()
    }

    #[cfg(target_os = "macos")]
    fn is_nodev(&self) -> bool {
        use std::mem::MaybeUninit;
        use std::os::fd::AsRawFd;

        let directory = fs::File::open(&self.root).unwrap();
        let mut volume = MaybeUninit::<libc::statfs>::uninit();
        // SAFETY: The descriptor is live and fstatfs initializes the supplied buffer on success.
        assert_eq!(
            unsafe { libc::fstatfs(directory.as_raw_fd(), volume.as_mut_ptr()) },
            0
        );
        // SAFETY: The successful fstatfs initialized volume.
        unsafe { volume.assume_init() }.f_flags & libc::MNT_NODEV as u32 != 0
    }

    fn write(&self, path: &str, content: &str) {
        let path = self.path(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    fn configure_store(&self, configured: bool) {
        let stores = if configured {
            "{ files: { type: local, properties: { path: ../store } } }"
        } else {
            "{}"
        };
        self.write(
            "portable/config.yaml",
            &format!("schema_version: 2\ndefault_profile: base\nprofile_discovery: {{ paths: [profiles] }}\nstores: {stores}\n"),
        );
    }

    fn literal(&self, generation: u32) {
        self.write(
            PROFILE,
            &format!("schema_version: {generation}\nid: base\nresources:\n  tree:\n    type: file\n    properties: {{ kind: directory, operation: copy, source: {{ store: files, path: tree }}, target: ~/target }}\n"),
        );
    }

    fn run(&self, arguments: &[&str], configured: bool) -> Output {
        child::run(self.command(arguments, configured), &self.root)
    }

    fn command(&self, arguments: &[&str], configured: bool) -> Command {
        let mut command = Command::new(&self.binary);
        command
            .current_dir(self.path("cwd"))
            .env("HOME", self.path("home"))
            .env("USERPROFILE", self.path("home"))
            .env("XDG_CONFIG_HOME", self.path("config"))
            .env("XDG_STATE_HOME", self.path("state"))
            .env("APPDATA", self.path("config"))
            .env("LOCALAPPDATA", self.path("state"))
            .args(arguments);
        if configured {
            command.args(["--config", CONFIG]);
        }
        command
    }

    fn read_only(&self, arguments: &[&str], configured: bool) -> Output {
        let before = self.snapshot("");
        let output = self.run(arguments, configured);
        assert_eq!(self.snapshot(""), before, "read-only command {arguments:?}");
        output
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    fn apply(&self, kind: &str, committed: u8) {
        expect(
            self.run(&["apply", "--yes", "--verbose"], true),
            0,
            &[
                kind,
                &format!("apply completed: {committed} committed actions"),
            ],
        );
    }

    fn snapshot(&self, path: &str) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
        fn visit(path: &Path, entries: &mut BTreeMap<PathBuf, Option<Vec<u8>>>) {
            if fs::metadata(path).unwrap().is_dir() {
                entries.insert(path.to_owned(), None);
                for entry in fs::read_dir(path).unwrap() {
                    visit(&entry.unwrap().path(), entries);
                }
            } else {
                entries.insert(path.to_owned(), Some(fs::read(path).unwrap()));
            }
        }
        let mut entries = BTreeMap::new();
        visit(&self.path(path), &mut entries);
        entries
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    fn state(&self) -> Value {
        serde_json::from_slice(&fs::read(self.path(STATE)).unwrap()).unwrap()
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    fn target_is_absent(&self) {
        assert_eq!(
            fs::symlink_metadata(self.path(TARGET)).unwrap_err().kind(),
            std::io::ErrorKind::NotFound
        );
    }

    fn assert_no_temporary(&self, target_present: bool) {
        let entries = fs::read_dir(self.path("home"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        assert_eq!(entries.len(), usize::from(target_present));
        if target_present {
            assert_eq!(entries[0], "target");
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.root).unwrap();
    }
}

fn expect(output: Output, code: i32, fragments: &[&str]) -> Output {
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.status.code(), Some(code), "{text}");
    for fragment in fragments {
        assert!(text.contains(fragment), "missing {fragment:?}: {text}");
    }
    output
}

fn report(output: Output, code: i32) -> Value {
    serde_json::from_slice(&expect(output, code, &[]).stdout).unwrap()
}

#[test]
fn directory_copy_schema_gate_matches_the_public_report_generation() {
    let fixture = Fixture::new(cargo_binary());
    #[cfg(target_os = "macos")]
    if !fixture.is_nodev() {
        fs::remove_file(fixture.path("store/tree/data")).unwrap();
        fs::remove_file(fixture.path("store/tree/deleted")).unwrap();
    }
    let diff = report(fixture.read_only(&["diff", "--format", "json"], false), 0);
    assert_eq!(diff["format_version"], 4);
    for generation in [7, 8, 9] {
        fixture.literal(generation);
        expect(
            fixture.read_only(&["validate"], true),
            2,
            &[&format!(
                "unsupported schema_version {generation}; expected 10"
            )],
        );
    }
    fixture.literal(10);
    expect(
        fixture.read_only(&["validate"], true),
        0,
        &["valid profile: base"],
    );
}

#[test]
#[ignore = "run in the targeted Directory Copy integration suite"]
fn directory_copy_cutover_preserves_legacy_migration_diagnostics() {
    let fixture = Fixture::new(cutover_binary());
    for schema in [6, 7] {
        fixture.literal(schema);
        expect(
            fixture.read_only(&["validate"], true),
            2,
            &[
                &format!("unsupported schema_version {schema}; expected 10"),
                "loadout migrate --config",
            ],
        );
    }
    fixture.write(
        STATE,
        r#"{"schema_version":7,"resources":{},"active_operation":null,"manual_resolutions":[]}"#,
    );
    expect(
        fixture.read_only(&["diff", "--format", "json"], false),
        2,
        &[
            "unsupported task state schema 7",
            "loadout migrate --config",
        ],
    );
}

#[test]
#[ignore = "run in the targeted Directory Copy integration suite"]
fn directory_copy_cutover_accepts_a_composed_and_bound_declaration() {
    let fixture = Fixture::new(cutover_binary());
    #[cfg(target_os = "macos")]
    if !fixture.is_nodev() {
        fs::remove_file(fixture.path("store/tree/data")).unwrap();
        fs::remove_file(fixture.path("store/tree/deleted")).unwrap();
    }
    expect(
        fixture.read_only(&["validate"], true),
        0,
        &["valid profile: base"],
    );
    fixture.write(
        PROFILE,
        "schema_version: 10\nid: base\nincludes: [{ id: template, as: bound, with: { kind: directory, operation: copy } }]\nresources: {}\n",
    );
    fixture.write(
        "portable/profiles/template.yaml",
        "schema_version: 10\nid: template\nparameters: { kind: string, operation: string }\nresources:\n  tree:\n    type: file\n    properties: { kind: { parameter: kind }, operation: { parameter: operation }, source: { store: files, path: tree }, target: ~/target }\n",
    );
    expect(
        fixture.read_only(&["validate"], true),
        0,
        &["valid profile: base"],
    );
    let desired = report(
        fixture.read_only(&["resource", "list", "--format", "json"], true),
        0,
    );
    assert_eq!(desired["format_version"], 4);
    assert_eq!(desired["resources"][0]["resource_id"], "base/bound/tree");
    assert_eq!(desired["resources"][0]["kind"], "directory_copy");
    assert!(desired["resources"][0].get("entries").is_none());
    for arguments in [
        ["config", "list", "--format", "json"],
        ["profile", "list", "--format", "json"],
    ] {
        let report = report(fixture.read_only(&arguments, true), 0);
        assert_eq!(report["format_version"], 4, "{arguments:?}");
    }
    let known = report(
        fixture.read_only(&["resource", "list", "--known", "--format", "json"], false),
        0,
    );
    assert_eq!(known["format_version"], 4);
    assert!(known["resources"].as_array().unwrap().is_empty());
    expect(
        fixture.read_only(&["resource", "show", "base/bound/tree"], true),
        0,
        &["base/bound/tree", "directory copy"],
    );
    expect(fixture.run(&["init"], false), 0, &["initialized"]);
    assert!(
        fs::read_to_string(fixture.path("cwd/.loadout/profiles/base.yaml"))
            .unwrap()
            .starts_with("schema_version: 10\n")
    );
    expect(
        fixture.read_only(&["validate", "--config", ".loadout/config.yaml"], false),
        0,
        &["valid profile: base"],
    );
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
#[test]
#[ignore = "run in the targeted Directory Copy integration suite"]
fn directory_copy_cutover_creates_noops_replaces_and_recreates() {
    use std::fs::{File, FileTimes};
    use std::time::{Duration, SystemTime};

    let fixture = Fixture::new(cutover_binary());
    #[cfg(target_os = "macos")]
    if !fixture.is_nodev() {
        let home = fixture.snapshot("home");
        let source = fixture.snapshot(SOURCE);
        expect(
            fixture.run(&["apply", "--yes"], true),
            1,
            &["Resolution", "nodev mount"],
        );
        assert_eq!(fixture.snapshot("home"), home);
        assert_eq!(fixture.snapshot(SOURCE), source);
        assert!(!fixture.path(STATE).exists());
        fixture.assert_no_temporary(false);
        println!("Confirmed write-free rejection on APFS without nodev.");
        return;
    }
    let source = fixture.path(SOURCE);
    let target = fixture.path(TARGET);
    let profile = fs::read_to_string(fixture.path(PROFILE)).unwrap().replace(
        "resources:\n  tree:\n",
        "stages: { deploy: { after: [] } }\nresources:\n  tree:\n    stage: deploy\n",
    );
    fixture.write(PROFILE, &profile);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(source.join("data"), fs::Permissions::from_mode(0o755)).unwrap();
    }
    let initial_source = fixture.snapshot(SOURCE);
    let plan = report(fixture.read_only(&["plan", "--format", "json"], true), 0);
    assert_eq!(plan["format_version"], 4);
    assert_eq!(plan["actions"][0]["kind"], "create_directory_copy");
    assert_eq!(plan["actions"][0]["reason"], "target_missing");
    expect(
        fixture.read_only(&["apply", "--dry-run", "--yes"], true),
        0,
        &[
            "create_directory_copy base/tree",
            "effective phase: stage/base/deploy",
        ],
    );
    fixture.target_is_absent();
    assert!(!fixture.path(STATE).exists());
    fixture.assert_no_temporary(false);

    expect(
        fixture.run(&["apply", "--yes"], true),
        0,
        &[
            "create_directory_copy base/tree",
            "effective phase: stage/base/deploy",
            "apply completed: 1 committed actions",
        ],
    );
    assert_eq!(
        fs::read(target.join("data")).unwrap(),
        b"original primary bytes\n"
    );
    assert!(target.join("empty").is_dir());
    fixture.assert_no_temporary(true);
    assert_eq!(fixture.snapshot(SOURCE), initial_source);
    let before = fixture.state();
    assert_eq!(before["schema_version"], 10);
    assert_eq!(
        before["resources"]["base/tree"]["effect"]["kind"],
        "directory_copy"
    );
    assert!(before["active_operation"].is_null());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&target), 0o700);
        assert_eq!(mode(&target.join("empty")), 0o700);
        assert_eq!(mode(&target.join("data")), 0o600);
        assert_eq!(mode(&source.join("data")), 0o755);
        fs::set_permissions(target.join("data"), fs::Permissions::from_mode(0o755)).unwrap();
    }
    let earlier = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
    for path in [source.join("data"), target.join("data")] {
        File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_times(FileTimes::new().set_modified(earlier))
            .unwrap();
    }
    fixture.apply("noop base/tree", 0);
    assert_eq!(fixture.state(), before);
    let equal = report(fixture.read_only(&["status", "--format", "json"], true), 0);
    assert_eq!(equal["resources"][0]["source_changes"], json!([]));
    assert_eq!(equal["resources"][0]["target_changes"], json!([]));

    fixture.write("store/tree/data", "modified primary bytes\n");
    fs::remove_file(source.join("deleted")).unwrap();
    fs::create_dir(source.join("added-empty")).unwrap();
    fs::remove_dir(source.join("empty")).unwrap();
    fs::write(source.join("empty"), b"formerly an empty directory\n").unwrap();
    let changed = report(fixture.read_only(&["status", "--format", "json"], true), 0);
    assert_eq!(changed["format_version"], 4);
    assert_eq!(
        changed["resources"][0]["source_changes"],
        json!([
            { "path": ["added-empty"], "change": "added" },
            { "path": ["data"], "change": "changed" },
            { "path": ["deleted"], "change": "removed" },
            { "path": ["empty"], "change": "changed" }
        ])
    );
    assert_eq!(changed["resources"][0]["target_changes"], json!([]));
    let final_source = fixture.snapshot(SOURCE);
    fixture.apply("replace_directory_copy base/tree", 1);
    assert_eq!(
        fs::read(target.join("data")).unwrap(),
        b"modified primary bytes\n"
    );
    assert!(!target.join("deleted").exists());
    assert!(target.join("added-empty").is_dir());
    assert_eq!(
        fs::read(target.join("empty")).unwrap(),
        b"formerly an empty directory\n"
    );
    fixture.assert_no_temporary(true);
    assert_eq!(fixture.snapshot(SOURCE), final_source);
    let replaced = fixture.state();
    assert_ne!(
        replaced["resources"]["base/tree"]["effect"]["content_fingerprint"],
        before["resources"]["base/tree"]["effect"]["content_fingerprint"]
    );
    assert!(replaced["active_operation"].is_null());

    fs::rename(&target, fixture.path("operator-moved")).unwrap();
    let missing = report(fixture.read_only(&["status", "--format", "json"], true), 0);
    assert_eq!(missing["resources"][0]["source_changes"], json!([]));
    assert!(missing["resources"][0].get("target_changes").is_none());
    assert_eq!(
        missing["resources"][0]["observations"][0]["result"]["status"],
        "missing"
    );
    fixture.apply("create_directory_copy base/tree", 1);
    assert_eq!(fixture.state(), replaced);
    fixture.assert_no_temporary(true);
    assert_eq!(
        fs::read(fixture.path("operator-moved/data")).unwrap(),
        b"modified primary bytes\n"
    );
}

#[cfg(windows)]
#[test]
fn directory_copy_ntfs_creates_distinct_missing_target_names() {
    for targets in [
        &["editor", "editor-config"][..],
        &["設定"],
        &["設定", "編集"],
        &["café", "cafè", "cafê"],
    ] {
        let fixture = Fixture::new(cutover_binary());
        let mut profile = String::from("schema_version: 10\nid: base\nresources:\n");
        for (index, target) in targets.iter().enumerate() {
            profile.push_str(&format!(
                "  tree{index}:\n    type: file\n    properties: {{ kind: directory, operation: copy, source: {{ store: files, path: tree }}, target: ~/{target} }}\n"
            ));
        }
        fixture.write(PROFILE, &profile);
        let planned = report(fixture.read_only(&["plan", "--format", "json"], true), 0);
        let actions = planned["actions"].as_array().unwrap();
        assert_eq!(actions.len(), targets.len());
        assert!(
            actions
                .iter()
                .all(|action| action["kind"] == "create_directory_copy")
        );
        fixture.apply(
            "create_directory_copy",
            u8::try_from(targets.len()).unwrap(),
        );
        let actual = fs::read_dir(fixture.path("home"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(
            actual,
            targets.iter().map(|name| (*name).to_owned()).collect()
        );
        for target in targets {
            assert_eq!(
                fs::read(fixture.path(&format!("home/{target}/data"))).unwrap(),
                b"original primary bytes\n"
            );
        }
        assert!(fixture.state()["active_operation"].is_null());
    }
}

#[cfg(windows)]
#[test]
fn directory_copy_ntfs_blocks_missing_case_and_short_name_collisions_before_writes() {
    for (first, second, reason) in [
        ("editor", "EDITOR", "conflicting path"),
        ("abc def", "ABCDEF~1", "cannot establish disjointness"),
        ("é", "É", "cannot establish disjointness"),
        ("café", "CAFÉ", "cannot establish disjointness"),
        ("Å", "Å", "cannot establish disjointness"),
    ] {
        let fixture = Fixture::new(cutover_binary());
        fixture.write(PROFILE, &format!(
            "schema_version: 10\nid: base\nresources:\n  first:\n    type: file\n    properties: {{ kind: directory, operation: copy, source: {{ store: files, path: tree }}, target: '~/{first}' }}\n  second:\n    type: file\n    properties: {{ kind: directory, operation: copy, source: {{ store: files, path: tree }}, target: '~/{second}' }}\n"
        ));
        let home = fixture.snapshot("home");
        let source = fixture.snapshot(SOURCE);
        expect(fixture.run(&["apply", "--yes"], true), 2, &[reason]);
        assert_eq!(fixture.snapshot("home"), home);
        assert_eq!(fixture.snapshot(SOURCE), source);
        assert!(!fixture.path(STATE).exists());
    }
}

#[cfg(any(target_os = "linux", windows))]
#[test]
#[ignore = "requires a supported native filesystem and a disposable fixture"]
fn directory_copy_capability_rejection_leaves_no_new_tree_or_operation() {
    let fixture = Fixture::new(cutover_binary());
    let source = fixture.snapshot(SOURCE);
    #[cfg(target_os = "linux")]
    let output = {
        use std::os::unix::fs::PermissionsExt;

        // SAFETY: geteuid takes no arguments and only returns the effective user ID.
        let effective_user = unsafe { libc::geteuid() };
        assert_ne!(
            effective_user, 0,
            "run this permission fixture without root"
        );
        let home = fixture.path("home");
        let original = fs::metadata(&home).unwrap().permissions();
        fs::set_permissions(&home, fs::Permissions::from_mode(0o500)).unwrap();
        let output = fixture.run(&["apply", "--yes"], true);
        fs::set_permissions(&home, original).unwrap();
        output
    };
    #[cfg(windows)]
    let output = {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_DELETE, FILE_SHARE_READ,
        };

        let _read_handle = fs::File::options()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(fixture.path("home"))
            .unwrap();
        fixture.run(&["apply", "--yes"], true)
    };
    expect(output, 2, &["apply failed during Preflight"]);
    assert_eq!(fixture.snapshot(SOURCE), source);
    assert!(!fixture.path(STATE).exists());
    fixture.assert_no_temporary(false);
    fixture.apply("create_directory_copy base/tree", 1);
}

#[cfg(target_os = "linux")]
#[test]
fn directory_copy_ext4_extra_payload_blocks_apply_before_target_or_state_writes() {
    use rustix::fs::{XattrFlags, setxattr};

    let fixture = Fixture::new(cargo_binary());
    fixture.apply("create_directory_copy base/tree", 1);
    fixture.write("store/tree/data", "changed source\n");
    let source = fixture.path("store/tree/data");
    setxattr(
        &source,
        "user.directory-copy",
        b"extra",
        XattrFlags::empty(),
    )
    .unwrap();
    let before = fixture.snapshot("");
    assert!(fixture.state()["active_operation"].is_null());
    expect(
        fixture.run(&["apply", "--yes"], true),
        2,
        &["unsafe tree entry", "ExtraPayload"],
    );
    assert_eq!(fixture.snapshot(""), before);
    assert!(fixture.state()["active_operation"].is_null());
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires unprivileged access on a native ext4 fixture"]
fn directory_copy_ext4_unavailable_observation_blocks_apply_before_target_or_state_writes() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::new(cargo_binary());
    fixture.apply("create_directory_copy base/tree", 1);
    fixture.write("store/tree/data", "changed source\n");
    let before = fixture.snapshot("");
    assert!(fixture.state()["active_operation"].is_null());
    let target_file = fixture.path("home/target/data");
    let original = fs::metadata(&target_file).unwrap().permissions();
    fs::set_permissions(&target_file, fs::Permissions::from_mode(0o0)).unwrap();
    let probe = fs::File::open(&target_file);
    let output = fixture.run(&["apply", "--yes"], true);
    fs::set_permissions(&target_file, original).unwrap();

    assert_eq!(
        probe.unwrap_err().kind(),
        std::io::ErrorKind::PermissionDenied
    );
    expect(
        output,
        2,
        &[
            "blocked plan",
            "Target observation unavailable",
            target_file.to_str().unwrap(),
        ],
    );
    assert_eq!(fixture.snapshot(""), before);
    assert!(fixture.state()["active_operation"].is_null());
}

#[cfg(windows)]
fn inherited_acl_principals(path: &Path) -> (bool, bool) {
    use std::os::windows::ffi::OsStrExt;
    use std::ptr::{addr_of, null_mut};
    use windows_sys::Win32::Security::{
        ACCESS_ALLOWED_ACE, ACE_HEADER, DACL_SECURITY_INFORMATION, GetAce, GetFileSecurityW,
        GetSecurityDescriptorDacl, INHERITED_ACE, IsWellKnownSid, WinInteractiveSid, WinNetworkSid,
    };

    // ACCESS_ALLOWED_ACE_TYPE from winnt.h.
    const ACCESS_ALLOWED: u8 = 0;
    let path: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let mut length = 0;
    // SAFETY: A zero-length buffer requests the descriptor size without storing a descriptor.
    unsafe {
        GetFileSecurityW(
            path.as_ptr(),
            DACL_SECURITY_INFORMATION,
            null_mut(),
            0,
            &mut length,
        )
    };
    assert!(length > 0, "{}", std::io::Error::last_os_error());
    let mut storage = vec![0usize; (length as usize).div_ceil(size_of::<usize>())];

    let descriptor = storage.as_mut_ptr().cast();
    let mut dacl = null_mut();
    let mut present = 0;
    let mut defaulted = 0;
    let mut interactive = false;
    let mut network = false;
    // SAFETY: The descriptor buffer is aligned and writable. The returned ACL, ACE, and SID
    // pointers refer to the validated descriptor and are used only while its buffer is live.
    unsafe {
        assert_ne!(
            GetFileSecurityW(
                path.as_ptr(),
                DACL_SECURITY_INFORMATION,
                descriptor,
                length,
                &mut length
            ),
            0,
            "{}",
            std::io::Error::last_os_error(),
        );
        assert_ne!(
            GetSecurityDescriptorDacl(descriptor, &mut present, &mut dacl, &mut defaulted),
            0
        );
        assert!(present != 0 && !dacl.is_null());
        for index in 0..u32::from((*dacl).AceCount) {
            let mut ace = null_mut();
            assert_ne!(GetAce(dacl, index, &mut ace), 0);
            let header = &*ace.cast::<ACE_HEADER>();
            if header.AceType == ACCESS_ALLOWED && u32::from(header.AceFlags) & INHERITED_ACE != 0 {
                let allowed = ace.cast::<ACCESS_ALLOWED_ACE>();
                let sid = addr_of!((*allowed).SidStart).cast_mut().cast();
                interactive |= IsWellKnownSid(sid, WinInteractiveSid) != 0;
                network |= IsWellKnownSid(sid, WinNetworkSid) != 0;
            }
        }
    }
    (interactive, network)
}

#[cfg(windows)]
#[test]
#[ignore = "run in the targeted Directory Copy integration suite"]
fn directory_copy_cutover_uses_destination_security_inheritance() {
    const SOURCE_PRINCIPAL: &str = "S-1-5-4";
    const DESTINATION_PRINCIPAL: &str = "S-1-5-2";

    let fixture = Fixture::new(cutover_binary());
    for (path, principal) in [(SOURCE, SOURCE_PRINCIPAL), ("home", DESTINATION_PRINCIPAL)] {
        let mut command = Command::new("icacls.exe");
        command
            .arg(fixture.path(path))
            .args(["/grant", &format!("*{principal}:(OI)(CI)(RX)")]);
        expect(child::run(command, &fixture.root), 0, &[]);
    }
    fixture.write("store/tree/permission-marker", "disposable ACL fixture\n");

    let marker = fixture.path("store/tree/permission-marker");
    assert_eq!(inherited_acl_principals(&marker), (true, false));
    fixture.apply("create_directory_copy base/tree", 1);
    for path in [TARGET, "home/target/empty", "home/target/permission-marker"] {
        assert_eq!(
            inherited_acl_principals(&fixture.path(path)),
            (false, true),
            "{path}"
        );
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
#[test]
#[ignore = "run in the targeted Directory Copy integration suite"]
fn directory_copy_cutover_withdraws_and_forgets_without_the_old_store() {
    for missing in [false, true] {
        let fixture = Fixture::new(cutover_binary());
        #[cfg(target_os = "macos")]
        if !fixture.is_nodev() {
            return;
        }
        fixture.apply("create_directory_copy base/tree", 1);
        fixture.write(PROFILE, "schema_version: 10\nid: base\nresources: {}\n");
        fixture.configure_store(false);
        fs::rename(fixture.path("store"), fixture.path("operator-held-store")).unwrap();
        assert!(!fixture.path(SOURCE).exists());
        if missing {
            fs::rename(fixture.path(TARGET), fixture.path("operator-held-target")).unwrap();
            fixture.target_is_absent();
        }
        let mut expected = fixture.snapshot("");
        expected.retain(|path, _| {
            !path.starts_with(fixture.path(TARGET)) && *path != fixture.path(STATE)
        });

        let kind = if missing {
            "forget_missing base/tree"
        } else {
            "remove_directory_copy base/tree"
        };
        expect(fixture.read_only(&["apply", "--dry-run"], true), 0, &[kind]);
        fixture.apply(kind, 1);
        let state = fixture.state();
        assert_eq!(state["resources"], json!({}));
        assert!(state["active_operation"].is_null());
        fixture.target_is_absent();
        fixture.assert_no_temporary(false);
        let mut actual = fixture.snapshot("");
        actual.remove(&fixture.path(STATE));
        assert_eq!(actual, expected);
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
#[test]
#[ignore = "run in the targeted Directory Copy integration suite"]
fn directory_copy_cutover_blocks_stale_actions_when_the_protected_store_is_unprovable() {
    for missing in [false, true] {
        let fixture = Fixture::new(cutover_binary());
        #[cfg(target_os = "macos")]
        if !fixture.is_nodev() {
            return;
        }
        fixture.apply("create_directory_copy base/tree", 1);
        fixture.write(PROFILE, "schema_version: 10\nid: base\nresources: {}\n");
        fs::rename(fixture.path("store"), fixture.path("operator-held-store")).unwrap();
        if missing {
            fs::rename(fixture.path(TARGET), fixture.path("operator-held-target")).unwrap();
        }
        let before = fixture.snapshot("");
        let state = fixture.state();
        assert_eq!(
            state["resources"]["base/tree"]["effect"]["kind"],
            "directory_copy"
        );
        let reason = "cannot establish disjointness";
        expect(
            fixture.read_only(&["apply", "--dry-run"], true),
            2,
            &[reason],
        );
        expect(fixture.run(&["apply", "--yes"], true), 2, &[reason]);
        assert_eq!(fixture.snapshot(""), before);
        assert_eq!(fixture.state(), state);
        assert!(state["active_operation"].is_null());
        fixture.assert_no_temporary(!missing);
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
#[test]
#[ignore = "run in the targeted Directory Copy integration suite"]
fn directory_copy_cutover_blocks_unmanaged_and_drifted_trees() {
    let fixture = Fixture::new(cutover_binary());
    #[cfg(target_os = "macos")]
    if !fixture.is_nodev() {
        return;
    }
    fs::rename(fixture.path(SOURCE), fixture.path(TARGET)).unwrap();
    fs::create_dir_all(fixture.path("store/tree/empty")).unwrap();
    fixture.write("store/tree/data", "original primary bytes\n");
    fixture.write("store/tree/deleted", "will be removed from Source\n");
    let unmanaged = fixture.snapshot(TARGET);
    expect(
        fixture.read_only(&["apply", "--dry-run"], true),
        2,
        &["matching unmanaged tree"],
    );
    expect(
        fixture.run(&["apply", "--yes"], true),
        2,
        &["matching unmanaged tree"],
    );
    assert_eq!(fixture.snapshot(TARGET), unmanaged);
    assert!(!fixture.path(STATE).exists());
    fixture.assert_no_temporary(true);

    fs::rename(fixture.path(TARGET), fixture.path("unmanaged-original")).unwrap();
    fixture.apply("create_directory_copy base/tree", 1);
    fixture.write("store/tree/data", "changed source\n");
    let hard_link = fixture.path("operator-hardlink");
    fs::hard_link(fixture.path("home/target/data"), &hard_link).unwrap();
    let unsafe_target = report(fixture.read_only(&["status", "--format", "json"], true), 0);
    let row = &unsafe_target["resources"][0];
    assert_eq!(
        row["source_changes"],
        json!([{ "path": ["data"], "change": "changed" }])
    );
    assert!(row.get("target_changes").is_none());
    assert_eq!(row["observations"][0]["result"]["status"], "unsafe_tree");
    assert_eq!(
        row["observations"][0]["result"]["failing_path"]["display"],
        fixture.path("home/target/data").to_str().unwrap()
    );
    expect(
        fixture.read_only(&["apply", "--yes"], true),
        2,
        &["unsafe tree entry"],
    );
    fs::remove_file(hard_link).unwrap();
    fixture.write("home/target/local", "user-owned drift\n");
    let mut command = fixture.command(&["diff", "--format", "json"], false);
    command.env_remove("APPDATA").env_remove("XDG_CONFIG_HOME");
    let before_diff = fixture.snapshot("");
    let diff = report(child::run(command, &fixture.root), 0);
    assert_eq!(fixture.snapshot(""), before_diff);
    assert_eq!(diff["format_version"], 4);
    assert_eq!(
        diff["resources"][0]["target_changes"],
        json!([
            { "path": ["local"], "change": "added" }
        ])
    );
    let before = fixture.snapshot("");
    expect(
        fixture.run(&["apply", "--yes"], true),
        2,
        &["unexpected tree"],
    );
    assert_eq!(fixture.snapshot(""), before);
    fixture.write(PROFILE, "schema_version: 10\nid: base\nresources: {}\n");
    let stale = fixture.snapshot("");
    expect(
        fixture.run(&["apply", "--yes"], true),
        2,
        &["unexpected tree"],
    );
    assert_eq!(fixture.snapshot(""), stale);
    assert!(fixture.state()["active_operation"].is_null());
    fixture.assert_no_temporary(true);
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
#[test]
#[ignore = "run in the targeted Directory Copy integration suite"]
fn directory_copy_cutover_preserves_file_copy_apply() {
    let file = Fixture::new(cutover_binary());
    file.write(
        PROFILE,
        "schema_version: 10\nid: base\nresources:\n  file:\n    type: file\n    properties: { kind: file, operation: copy, source: { store: files, path: tree/data }, target: ~/target }\n",
    );
    file.apply("create_copy base/file", 1);
    assert_eq!(
        fs::read(file.path(TARGET)).unwrap(),
        b"original primary bytes\n"
    );
    assert_eq!(file.state()["schema_version"], 10);
    assert_eq!(
        file.state()["resources"]["base/file"]["effect"]["kind"],
        "file_copy"
    );
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "run in the targeted Directory Copy integration suite"]
fn directory_copy_cutover_preserves_task_only_apply() {
    let task = Fixture::new(cutover_binary());
    task.write(
        PROFILE,
        "schema_version: 10\nid: base\nresources:\n  job:\n    type: task\n    properties:\n      observe:\n        run: { process: { executable: /bin/sh, arguments: [-c, 'test -f effect'] } }\n        working_directory: ~/\n      apply:\n        run: { process: { executable: /bin/sh, arguments: [-c, 'touch effect'] } }\n        working_directory: ~/\n      persistent: true\n",
    );
    expect(
        task.run(&["apply", "--allow-observe", "--yes"], true),
        0,
        &["run_task base/job", "apply completed: 1 committed actions"],
    );
    assert!(task.path("home/effect").is_file());
    assert_eq!(task.state()["schema_version"], 10);
    assert_eq!(
        task.state()["resources"]["base/job"]["effect"]["kind"],
        "task"
    );
    assert!(task.state()["active_operation"].is_null());
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "run in the targeted Directory Copy integration suite"]
fn directory_copy_cutover_reloads_migrated_and_mixed_task_audits() {
    let fixture = Fixture::new(cutover_binary());
    let task = |name: &str, dependencies: &str| {
        format!(
            "  {name}:\n    type: task\n{dependencies}    properties:\n      observe:\n        run: {{ process: {{ executable: /bin/sh, arguments: [-c, 'touch {name}-observed; test -f {name}-effect'] }} }}\n        working_directory: ~/\n      apply:\n        run: {{ process: {{ executable: /bin/sh, arguments: [-c, 'touch {name}-effect; exit 3'] }} }}\n        working_directory: ~/\n      persistent: true\n"
        )
    };
    let apply = |fixture: &Fixture| {
        expect(
            fixture.run(&["apply", "--yes", "--allow-observe"], true),
            1,
            &["uncertain"],
        );
        fixture.state()
    };
    let resolve = |fixture: &Fixture, active: &Value, action_id: &str| {
        expect(
            fixture.run(
                &[
                    "resolve",
                    active["id"].as_str().unwrap(),
                    action_id,
                    "--as",
                    "forget-known",
                    "--yes",
                    "--allow-observe",
                ],
                false,
            ),
            0,
            &[],
        );
        let closed = fixture.state();
        assert!(closed["active_operation"].is_null());
        closed
    };
    fixture.write(
        PROFILE,
        &format!(
            "schema_version: 10\nid: base\nresources:\n{}",
            task("legacy", "")
        ),
    );
    let interrupted = apply(&fixture);
    assert_eq!(interrupted["schema_version"], 10);
    let active = &interrupted["active_operation"];
    let legacy_id = action_id(active, "base/legacy");
    let migrated = resolve(&fixture, active, legacy_id);
    assert_eq!(migrated["manual_resolutions"].as_array().unwrap().len(), 1);
    assert_eq!(migrated["schema_version"], 10);

    fixture.literal(10);
    let tree = fs::read_to_string(fixture.path(PROFILE)).unwrap();
    fixture.write(
        PROFILE,
        &format!(
            "{tree}{}{}",
            task("job", "    depends_on: [tree]\n"),
            task("tail", "    depends_on: [job]\n"),
        ),
    );
    expect(
        fixture.read_only(&["apply", "--dry-run"], true),
        2,
        &["observation"],
    );
    expect(fixture.run(&["apply", "--yes"], true), 2, &["observation"]);
    assert_eq!(fixture.state(), migrated);
    fixture.target_is_absent();
    assert!(!fixture.path("home/job-observed").exists());

    let mixed = apply(&fixture);
    assert!(fixture.path("home/target/data").is_file());
    assert!(fixture.path("home/job-effect").is_file());
    assert!(!fixture.path("home/tail-effect").exists());
    let active = &mixed["active_operation"];
    assert_eq!(active["schema_version"], 10);
    let tree_id = action_id(active, "base/tree");
    let job_id = action_id(active, "base/job");
    let tail_id = action_id(active, "base/tail");
    assert_eq!(active["actions"][tree_id]["status"], "succeeded");
    assert_eq!(active["actions"][job_id]["status"], "uncertain");
    assert_eq!(active["actions"][tail_id]["status"], "skipped");
    let closed = resolve(&fixture, active, job_id);
    assert_eq!(closed["resources"], mixed["resources"]);
    assert_eq!(
        closed["applied_lifecycle_topology"],
        mixed["applied_lifecycle_topology"]
    );
    let audits = closed["manual_resolutions"].as_array().unwrap();
    assert_eq!(audits.len(), 2);
    assert_eq!(audits[0], migrated["manual_resolutions"][0]);
    let context = &audits[1]["resolution_context"];
    assert_eq!(context["operation_schema_version"], 10);
    assert_eq!(context["operation_before"], *active);
    assert_eq!(
        context["operation_after"]["actions"][tail_id]["status"],
        "skipped"
    );

    let state_directory = fixture.path("state/loadout");
    let legacy_artifact = audits[0]["resolution_context"]["operation_before"]["actions"][legacy_id]
        ["artifact"]["path"]
        .as_str()
        .unwrap();
    let legacy_artifact = state_directory.join(legacy_artifact);
    if legacy_artifact.is_dir() {
        fs::rename(&legacy_artifact, fixture.path("operator-held-artifact")).unwrap();
    }
    fs::rename(fixture.path(SOURCE), fixture.path("operator-held-source")).unwrap();
    fs::rename(fixture.path(TARGET), fixture.path("operator-held-target")).unwrap();
    let known = report(
        fixture.read_only(&["resource", "list", "--known", "--format", "json"], false),
        0,
    );
    assert_eq!(known["resources"][0]["resource_id"], "base/tree");
    let diff = report(fixture.read_only(&["diff", "--format", "json"], false), 0);
    assert_eq!(diff["format_version"], 4);
    assert_eq!(
        diff["resources"][0]["observations"][0]["result"]["status"],
        "missing"
    );
    fs::rename(fixture.path("operator-held-source"), fixture.path(SOURCE)).unwrap();
    fs::rename(fixture.path("operator-held-target"), fixture.path(TARGET)).unwrap();
    for marker in ["home/job-observed", "home/tail-observed"] {
        fs::remove_file(fixture.path(marker)).unwrap();
    }
    for field in [
        "precondition",
        "publication_verified",
        "skip_reasons",
        "schema_version",
    ] {
        let mut tampered = closed.clone();
        let before =
            &mut tampered["manual_resolutions"][1]["resolution_context"]["operation_before"];
        match field {
            "precondition" => before["actions"][tree_id][field] = json!({}),
            "publication_verified" => before["actions"][tree_id][field] = json!(false),
            "skip_reasons" => before[field] = json!({}),
            _ => before[field] = json!(7),
        }
        fs::write(fixture.path(STATE), serde_json::to_vec(&tampered).unwrap()).unwrap();
        let unchanged = fixture.snapshot("");
        expect(
            fixture.run(&["apply", "--allow-observe", "--yes"], true),
            1,
            &[],
        );
        assert_eq!(fixture.snapshot(""), unchanged, "tamper case {field}");
    }
}

#[cfg(target_os = "linux")]
fn action_id<'a>(operation: &'a Value, resource: &str) -> &'a str {
    operation["actions"]
        .as_object()
        .unwrap()
        .iter()
        .find_map(|(id, action)| (action["resource_id"] == resource).then_some(id.as_str()))
        .unwrap()
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
#[test]
#[ignore = "run in the targeted Directory Copy integration suite"]
fn directory_copy_cutover_recovers_an_interrupted_withdrawal() {
    let fixture = Fixture::new(cutover_binary());
    #[cfg(target_os = "macos")]
    if !fixture.is_nodev() {
        return;
    }
    fixture.apply("create_directory_copy base/tree", 1);
    fixture.write(PROFILE, "schema_version: 10\nid: base\nresources: {}\n");
    fixture.configure_store(false);
    let mut interrupted = fixture.state();
    let known = &interrupted["resources"]["base/tree"];
    let target = &known["effect"]["target_path"];
    let topology = &interrupted["applied_lifecycle_topology"];
    assert_eq!(*topology, json!({"current": [], "historical": []}));

    // Seed the durable checkpoint immediately before interruption of the withdrawal.
    interrupted["active_operation"] = json!({
        "schema_version": 10,
        "id": "interrupted-tree-withdrawal",
        "desired_hash": format!("sha256:{}", "0".repeat(64)),
        "actions": {
            "base/tree": {
                "kind": "remove_directory_copy",
                "resource_id": "base/tree",
                "status": "running",
                "old_definition_hash": known["definition_hash"],
                "old_effect": known["effect"],
                "precondition": {
                    "kind": "expected_directory_copy",
                    "target_path": target,
                    "content_fingerprint": known["effect"]["content_fingerprint"],
                },
                "postcondition": {"kind": "missing", "target_path": target},
                "removal_started": true,
            }
        },
        "schedule": ["base/tree"],
        "skip_reasons": {},
        "graph": {
            "actions": [{
                "id": "base/tree",
                "resource_id": "base/tree",
                "role": "stale_remove",
                "topology_authority": topology,
                "topology_delta": {
                    "add_current_direct": [], "remove_current_direct": [],
                    "add_historical_direct": [], "remove_historical_direct": [],
                    "add_current_barriers": [], "remove_current_barriers": [],
                    "add_historical_barriers": [], "remove_historical_barriers": [],
                    "advance_current_barriers": [], "advance_historical_barriers": [],
                    "replace_current_barriers": [], "replace_historical_barriers": [],
                },
            }],
            "direct_edges": [], "barriers": [], "schedule": ["base/tree"],
            "stale_topology_snapshot": topology,
        },
    });
    fixture.write(STATE, &serde_json::to_string(&interrupted).unwrap());
    fs::rename(fixture.path(TARGET), fixture.path("operator-held-target")).unwrap();
    fs::rename(fixture.path("store"), fixture.path("operator-held-store")).unwrap();
    fixture.target_is_absent();
    let target_contents = fixture.snapshot("operator-held-target");
    let store_contents = fixture.snapshot("operator-held-store");

    let diff = report(fixture.read_only(&["diff", "--format", "json"], false), 0);
    assert_eq!(
        diff["active_operation"]["operation_id"],
        "interrupted-tree-withdrawal"
    );
    expect(
        fixture.run(&["apply", "--yes"], true),
        0,
        &[
            "prior operation recovery: interrupted-tree-withdrawal",
            "base/tree: Running -> Succeeded",
            "apply completed: 0 committed actions",
        ],
    );
    let recovered = fixture.state();
    assert!(recovered["active_operation"].is_null());
    assert_eq!(recovered["resources"], json!({}));
    assert_eq!(
        recovered["applied_lifecycle_topology"],
        interrupted["applied_lifecycle_topology"]
    );
    fixture.assert_no_temporary(false);
    assert_eq!(fixture.snapshot("operator-held-target"), target_contents);
    assert_eq!(fixture.snapshot("operator-held-store"), store_contents);
}
