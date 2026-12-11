use std::cell::RefCell;
use std::ffi::CString;
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::fd::AsRawFd as _;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _, symlink};
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use super::super::{EntryError, TreeHandle, UnsafeTreeEntry};
use super::{local_apfs, require_primary_payload, verify_volume, volume_capabilities};
use crate::domain::paths::ResolvedPath;
use crate::executor::directory_copy::{TreeCapability, TreeExecutionError, TreeExecutor};
use crate::inspection::directory_copy::{TreeObservation, TreePath, observe_target, require_same};
use crate::test_support::forbid_mutation;

thread_local! {
    static BEFORE_CHILD_OPEN: RefCell<Option<Box<dyn FnOnce()>>> = const { RefCell::new(None) };
}

pub(super) fn before_child_open() {
    if let Some(hook) = BEFORE_CHILD_OPEN.take() {
        hook();
    }
}

struct Fixture(ResolvedPath);

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().canonicalize().unwrap().join(format!(
            "loadout-directory-copy-apfs-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        Self(ResolvedPath::from_platform_canonicalized(root).unwrap())
    }

    fn path(&self, name: &str) -> ResolvedPath {
        ResolvedPath::new(self.0.as_path().join(name)).unwrap()
    }

    fn open(&self) -> TreeHandle {
        TreeHandle::open_anchor(self.0.as_path()).unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(self.0.as_path()).unwrap();
    }
}

fn require_absent(parent: &TreeHandle, name: &str) {
    assert!(matches!(
        parent.open_child(name.as_ref()),
        Err(EntryError::Io(error)) if error.kind() == io::ErrorKind::NotFound
    ));
    assert!(!parent.names().unwrap().contains(&name.into()));
}

fn raw_sync(file: &File, full: bool) -> io::Result<()> {
    // SAFETY: The descriptor is live, and both sync calls need no further arguments.
    let result = unsafe {
        if full {
            libc::fcntl(file.as_raw_fd(), libc::F_FULLFSYNC)
        } else {
            libc::fsync(file.as_raw_fd())
        }
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[test]
#[ignore = "requires the native APFS evidence job"]
fn native_directory_copy_apfs_anchor_rejects_intermediate_symlinks() {
    let fixture = Fixture::new();
    let real = fixture.path("real/child");
    fs::create_dir_all(real.as_path()).unwrap();
    symlink(
        fixture.path("real").as_path(),
        fixture.path("alias").as_path(),
    )
    .unwrap();

    TreeHandle::open_anchor(real.as_path()).unwrap();
    assert!(matches!(
        TreeHandle::open_anchor(fixture.path("alias/child").as_path()),
        Err(EntryError::Unsafe(UnsafeTreeEntry::LinkOrReparsePoint))
    ));
}

#[test]
#[ignore = "requires the native APFS evidence job"]
fn native_directory_copy_apfs_capability_preflight_is_write_free() {
    let fixture = Fixture::new();
    let executor = TreeExecutor::new(&fixture.0, &fixture.0);
    let target = fixture.path("target");
    let existing = fixture.path("existing");
    fs::create_dir(existing.as_path()).unwrap();
    fs::write(existing.as_path().join("payload"), b"unchanged").unwrap();
    {
        let _read_only = forbid_mutation();
        executor.require_missing(&target).unwrap();
        for (path, capability) in [
            (&target, TreeCapability::Forget),
            (&target, TreeCapability::StageAndPublish),
            (&existing, TreeCapability::Remove),
        ] {
            executor.require_capabilities(path, capability).unwrap();
        }
        let error = executor
            .require_capabilities(&existing, TreeCapability::Forget)
            .unwrap_err();
        assert!(
            error.to_string().contains("expected safe absence"),
            "{error}"
        );
    }
    require_absent(&fixture.open(), "target");
    assert_eq!(fixture.open().names().unwrap(), ["existing"]);
    assert_eq!(
        fs::read(existing.as_path().join("payload")).unwrap(),
        b"unchanged"
    );
    println!("APFS preflight proved capabilities and rejected an invalid absence without writes");
}

#[test]
#[ignore = "requires the native APFS evidence job"]
fn native_directory_copy_apfs_rejects_fifo_substitution_between_kind_check_and_open() {
    let fixture = Fixture::new();
    let target = fixture.path("entry");
    let original = fixture.path("moved-regular-file");
    fs::write(target.as_path(), b"original regular file").unwrap();
    BEFORE_CHILD_OPEN.with(|hook| {
        let target = target.clone();
        let original = original.clone();
        *hook.borrow_mut() = Some(Box::new(move || {
            fs::rename(target.as_path(), original.as_path()).unwrap();
            let target = CString::new(target.as_path().as_os_str().as_bytes()).unwrap();
            // SAFETY: The fixture path is NUL-terminated and valid for the call.
            let result = unsafe { libc::mkfifo(target.as_ptr(), 0o600) };
            assert_eq!(result, 0, "{}", io::Error::last_os_error());
        }));
    });
    let result = fixture.open().open_child("entry".as_ref());
    assert!(matches!(
        result,
        Err(EntryError::Io(error)) if error.to_string() == "APFS entry changed while opening"
    ));
    assert!(
        fs::symlink_metadata(target.as_path())
            .unwrap()
            .file_type()
            .is_fifo()
    );
    assert_eq!(
        fs::read(original.as_path()).unwrap(),
        b"original regular file"
    );
    println!("APFS FIFO substituted after statat was rejected by the retained handle check");
}

#[test]
#[ignore = "requires the native APFS evidence job"]
fn native_directory_copy_apfs_retained_publication_removal_and_sync() {
    let fixture = Fixture::new();
    let parent = fixture.open();
    println!(
        "APFS retained fixture {:?}: {:?}",
        fixture.0,
        verify_volume(&parent.file).unwrap()
    );
    let attributes = volume_capabilities(&parent.file).unwrap();
    let index = libc::VOL_CAPABILITIES_INTERFACES;
    let exclusive = libc::VOL_CAP_INT_RENAME_EXCL;
    assert_ne!(attributes.valid[index] & exclusive, 0);
    assert_ne!(attributes.capabilities[index] & exclusive, 0);
    println!("APFS retained parent reported VOL_CAP_INT_RENAME_EXCL");

    let temporary = parent.create_directory("temporary".as_ref()).unwrap();
    let empty = temporary.create_directory("empty".as_ref()).unwrap();
    let mut file = temporary.create_file("payload".as_ref()).unwrap();
    file.file.write_all(b"staged contents").unwrap();
    file.set_staged_permissions().unwrap();
    temporary.set_staged_permissions().unwrap();
    empty.set_staged_permissions().unwrap();
    assert_eq!(file.file.metadata().unwrap().mode() & 0o7777, 0o600);
    for directory in [&temporary, &empty] {
        assert_eq!(directory.file.metadata().unwrap().mode() & 0o7777, 0o700);
    }

    let mut sync_failures = Vec::new();
    let mut dir_sync = |label, directory: &TreeHandle| {
        let fsync = raw_sync(&directory.file, false);
        let fullfsync = directory.sync_directory();
        println!("{label}: fsync={fsync:?}, F_FULLFSYNC={fullfsync:?}");
        if fullfsync.is_err() {
            sync_failures.push(label);
        }
    };
    let file_sync = raw_sync(&file.file, false);
    let file_fullsync = raw_sync(&file.file, true);
    println!("staged regular file: fsync={file_sync:?}, F_FULLFSYNC={file_fullsync:?}");
    file.sync_file().unwrap();
    drop(file);
    dir_sync("staged empty child", &empty);
    dir_sync("staged root", &temporary);
    dir_sync("staged root pathname", &parent);
    drop(empty);

    assert!(matches!(
        parent.create_directory("temporary".as_ref()),
        Err(EntryError::Io(error)) if error.kind() == io::ErrorKind::AlreadyExists
    ));
    require_absent(&parent, "final");
    let late = parent.create_directory("final".as_ref()).unwrap();
    let staged_at_name = parent.open_child("temporary".as_ref()).unwrap();
    require_same(
        &staged_at_name,
        &temporary,
        fixture.path("temporary").as_path(),
    )
    .unwrap();
    let collision = parent
        .publish_child("temporary".as_ref(), staged_at_name, "final".as_ref())
        .unwrap_err();
    assert!(
        collision.kind() == io::ErrorKind::AlreadyExists
            || collision.raw_os_error() == Some(libc::ENOTEMPTY),
        "{collision}"
    );
    let final_at_name = parent.open_child("final".as_ref()).unwrap();
    require_same(&final_at_name, &late, fixture.path("final").as_path()).unwrap();
    assert!(final_at_name.names().unwrap().is_empty());
    let staged_at_name = parent.open_child("temporary".as_ref()).unwrap();
    require_same(
        &staged_at_name,
        &temporary,
        fixture.path("temporary").as_path(),
    )
    .unwrap();

    parent.remove_child("final".as_ref(), late).unwrap();
    parent
        .publish_child("temporary".as_ref(), staged_at_name, "final".as_ref())
        .unwrap();
    dir_sync("published final pathname", &parent);
    require_absent(&parent, "temporary");
    let published = parent.open_child("final".as_ref()).unwrap();
    require_same(&published, &temporary, fixture.path("final").as_path()).unwrap();
    assert_eq!(
        fs::read(fixture.path("final/payload").as_path()).unwrap(),
        b"staged contents"
    );

    for name in ["payload", "empty"] {
        let entry = published.open_child(name.as_ref()).unwrap();
        published.remove_child(name.as_ref(), entry).unwrap();
    }
    dir_sync("emptied final directory", &published);
    parent.remove_child("final".as_ref(), published).unwrap();
    dir_sync("withdrawn final pathname", &parent);
    require_absent(&fixture.open(), "final");
    println!(
        "APFS exclusive collision preserved the late empty directory, then publication and withdrawal completed"
    );
    assert!(
        sync_failures.is_empty(),
        "directory sync evidence unavailable at {sync_failures:?}"
    );
}

#[test]
#[ignore = "requires the native APFS evidence job"]
fn native_directory_copy_apfs_case_normalization_and_acl() {
    let fixture = Fixture::new();
    let parent = fixture.open();
    let capabilities = volume_capabilities(&parent.file).unwrap();
    let index = libc::VOL_CAPABILITIES_FORMAT;
    let case = libc::VOL_CAP_FMT_CASE_SENSITIVE;
    assert_ne!(capabilities.valid[index] & case, 0);
    let case_sensitive = capabilities.capabilities[index] & case != 0;
    if let Ok(expected) = std::env::var("LOADOUT_APFS_EXPECT_CASE_SENSITIVE") {
        assert_eq!(case_sensitive.to_string(), expected);
    }
    println!("APFS case_sensitive={case_sensitive}");

    for (first, alias, collides) in [("Exact", "exact", !case_sensitive), ("é", "e\u{301}", true)]
    {
        let entry = parent.create_file(first.as_ref()).unwrap();
        assert!(parent.names().unwrap().contains(&first.into()));
        let other = parent.create_file(alias.as_ref());
        if collides {
            assert!(matches!(
                other,
                Err(EntryError::Io(error)) if error.kind() == io::ErrorKind::AlreadyExists
            ));
            assert!(!parent.names().unwrap().contains(&alias.into()));
            let reopened = parent.open_child(alias.as_ref()).unwrap();
            require_same(&entry, &reopened, fixture.path(first).as_path()).unwrap();
        } else {
            assert_ne!(entry.identity, other.unwrap().identity);
            assert!(parent.names().unwrap().contains(&alias.into()));
        }
        println!("APFS exact names {first:?} and {alias:?}: aliases={collides}");
    }

    let acl_dir = parent.create_directory("acl".as_ref()).unwrap();
    let acl_file = acl_dir.create_file("payload".as_ref()).unwrap();
    let path = fixture.path("acl");
    let TreeObservation::Complete(before) = observe_target(&fixture.0, &fixture.0, &path) else {
        panic!("APFS fixture must support complete observation");
    };
    for (path, entry) in [
        (fixture.path("acl"), &acl_dir),
        (fixture.path("acl/payload"), &acl_file),
    ] {
        assert!(
            Command::new("/bin/chmod")
                .args(["+a", "everyone allow readattr"])
                .arg(path.as_path())
                .status()
                .unwrap()
                .success()
        );
        require_primary_payload(&entry.file).unwrap();
    }
    let TreeObservation::Complete(after) = observe_target(&fixture.0, &fixture.0, &path) else {
        panic!("APFS ACL metadata must not count as extra payload");
    };
    assert_eq!(before.manifest, after.manifest);
    println!("APFS ACL-only changes preserve the directory and file manifest");
}

#[test]
#[ignore = "requires the native APFS evidence job"]
fn native_directory_copy_apfs_staged_root_substitution() {
    let fixture = Fixture::new();
    let executor = TreeExecutor::new(&fixture.0, &fixture.0);
    for substituted in [false, true] {
        let temporary = fixture.path(if substituted {
            "substituted"
        } else {
            "unchanged"
        });
        let original = fixture.path("moved-stage");
        let old = fixture.path(if substituted { "keep" } else { "remove" });
        fs::create_dir(temporary.as_path()).unwrap();
        fs::write(temporary.as_path().join("file"), b"same bytes").unwrap();
        fs::write(old.as_path(), b"old bytes").unwrap();
        let TreeObservation::Complete(staged) = executor.observe(&temporary) else {
            panic!("APFS fixture must support complete observation");
        };
        let fingerprint = staged.manifest.fingerprint();
        if substituted {
            fs::rename(temporary.as_path(), original.as_path()).unwrap();
            fs::create_dir(temporary.as_path()).unwrap();
            fs::write(temporary.as_path().join("file"), b"same bytes").unwrap();
            let TreeObservation::Complete(observed) = executor.observe(&temporary) else {
                panic!("APFS fixture must support complete observation of the substituted root");
            };
            assert_eq!(observed.manifest.fingerprint(), fingerprint);
            assert_ne!(observed.root.identity, staged.root.identity);
        }
        let mut delete_attempts = 0;
        let check = executor.verify_staged(&temporary, fingerprint, &staged);
        if check.is_ok() {
            delete_attempts += 1;
            fs::remove_file(old.as_path()).unwrap();
        }
        if substituted {
            assert!(matches!(
                check,
                Err(TreeExecutionError::StagedSubstituted { .. })
            ));
            assert_eq!(fs::read(old.as_path()).unwrap(), b"old bytes");
            assert_eq!(
                fs::read(original.as_path().join("file")).unwrap(),
                b"same bytes"
            );
            assert_eq!(
                fs::read(temporary.as_path().join("file")).unwrap(),
                b"same bytes"
            );
            assert_eq!(delete_attempts, 0);
        } else {
            check.unwrap();
            assert!(!old.as_path().exists());
            assert_eq!(delete_attempts, 1);
        }
        println!(
            "APFS staged root substituted={substituted}: first delete attempts={delete_attempts}"
        );
    }
}

#[test]
#[ignore = "requires the native APFS evidence job"]
fn native_directory_copy_apfs_post_sync_ancestor_recheck() {
    let fixture = Fixture::new();
    let intermediate = fixture.path("intermediate");
    let moved = fixture.path("moved");
    let parent_path = fixture.path("intermediate/parent");
    let target = fixture.path("intermediate/parent/removed");
    fs::create_dir_all(parent_path.as_path()).unwrap();
    let location = TreePath::open(fixture.0.as_path(), &fixture.0, &target).unwrap();
    let parent = location.recheck_parent().unwrap();
    assert!(location.lookup(&parent).unwrap().is_none());
    let sync = parent.sync_directory();
    println!("APFS recovery parent F_FULLFSYNC={sync:?}");
    fs::rename(intermediate.as_path(), moved.as_path()).unwrap();
    symlink(moved.as_path(), intermediate.as_path()).unwrap();
    let endpoint = fs::metadata(parent_path.as_path()).unwrap();
    let original = parent.file.metadata().unwrap();
    assert_eq!(
        (endpoint.dev(), endpoint.ino()),
        (original.dev(), original.ino())
    );
    assert!(!target.as_path().exists());
    assert!(matches!(
        location.recheck_parent(),
        Err(TreeObservation::Unsafe { path, reason: UnsafeTreeEntry::LinkOrReparsePoint })
            if path == intermediate.as_path()
    ));
    fs::remove_file(intermediate.as_path()).unwrap();
    fs::rename(moved.as_path(), intermediate.as_path()).unwrap();
    assert!(
        location
            .lookup(&location.recheck_parent().unwrap())
            .unwrap()
            .is_none()
    );
    println!(
        "APFS post-sync ancestor symlink rejected despite matching endpoint; restored path passed recheck"
    );
    sync.unwrap();
}

#[test]
#[ignore = "requires a nested disposable APFS mount from the native evidence job"]
fn native_directory_copy_apfs_cross_mount() {
    let foreign = PathBuf::from(std::env::var_os("LOADOUT_APFS_FOREIGN_MOUNT").unwrap());
    let foreign =
        ResolvedPath::from_platform_canonicalized(foreign.canonicalize().unwrap()).unwrap();
    let parent = ResolvedPath::new(foreign.as_path().parent().unwrap().to_owned()).unwrap();
    let anchor = TreeHandle::open_anchor(parent.as_path()).unwrap();
    let mounted = TreeHandle::open_anchor(foreign.as_path()).unwrap();
    assert_ne!(anchor.mount, mounted.mount);
    assert_ne!(
        anchor.file.metadata().unwrap().dev(),
        mounted.file.metadata().unwrap().dev()
    );
    assert!(matches!(
        observe_target(&parent, &parent, &foreign),
        TreeObservation::Unsafe { path, reason: UnsafeTreeEntry::MountBoundary }
            if path == foreign.as_path()
    ));
    println!(
        "APFS foreign directory rejected: parent={:?}, foreign={:?}",
        anchor.mount, mounted.mount
    );

    let host = local_apfs(&anchor.file).unwrap();
    if host.f_flags & libc::MNT_NODEV as u32 == 0 {
        let fixture = Fixture::new();
        let executor = TreeExecutor::new(&fixture.0, &fixture.0);
        let source = fixture.path("source");
        let payload = source.as_path().join("payload");
        let target = fixture.path("target");
        fs::create_dir(source.as_path()).unwrap();
        fs::write(&payload, b"unchanged").unwrap();
        {
            let _read_only = forbid_mutation();
            let error = executor
                .require_capabilities(&target, TreeCapability::StageAndPublish)
                .unwrap_err();
            assert!(
                error.to_string().contains("requires a nodev mount"),
                "{error}"
            );
            assert!(matches!(
                executor.observe(&source),
                TreeObservation::Unavailable { path, source }
                    if path == payload && source.to_string().contains("requires a nodev mount")
            ));
        }
        assert_eq!(fixture.open().names().unwrap(), ["source"]);
        assert_eq!(fs::read(&payload).unwrap(), b"unchanged");
        println!("Host APFS without nodev rejected file observation and staging before writes");
    } else {
        println!(
            "Host APFS reports nodev; native rejection on a dev-enabled APFS mount was unavailable"
        );
    }
}
