use super::{TreeObservation, UnsafeTreeEntry, observe, observe_source, observe_target};
use crate::domain::directory_copy::TreeEntryKind;
use crate::domain::paths::ResolvedPath;
use crate::inspection::source::resolve_store_root;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "loadout-directory-copy-{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        Self(root)
    }

    fn anchor(&self) -> ResolvedPath {
        ResolvedPath::from_platform_canonicalized(fs::canonicalize(&self.0).unwrap()).unwrap()
    }

    fn path(&self, name: &str) -> ResolvedPath {
        ResolvedPath::new(self.anchor().as_path().join(name)).unwrap()
    }

    fn tree(&self) -> ResolvedPath {
        self.path("tree")
    }

    fn observe(&self) -> TreeObservation {
        observe_source(&resolve_store_root(&self.0).unwrap(), &self.tree())
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn complete(observation: TreeObservation) -> super::CompleteTree {
    match observation {
        TreeObservation::Complete(tree) => tree,
        observation => panic!("expected complete tree, got {observation}"),
    }
}

fn assert_unsafe(observation: TreeObservation, entry: &Path, reason: UnsafeTreeEntry) {
    assert!(
        matches!(
            observation,
            TreeObservation::Unsafe { ref path, reason: actual } if path == entry && actual == reason
        ),
        "{observation:?}"
    );
}

#[test]
#[cfg_attr(target_os = "macos", ignore = "run during native APFS conformance")]
fn native_directory_copy_classifies_absence_only_below_observed_parents() {
    let fixture = Fixture::new();
    let anchor = fixture.anchor();
    let target = fixture.path("missing/target");
    assert!(matches!(
        observe_target(&anchor, &anchor, &target),
        TreeObservation::Unavailable { path, source } if path == fixture.path("missing").as_path() && source.kind() == std::io::ErrorKind::NotFound
    ));
    fs::create_dir(fixture.0.join("missing")).unwrap();
    assert!(matches!(
        observe_target(&anchor, &anchor, &target),
        TreeObservation::Missing
    ));
    fs::write(target.as_path(), "outside ownership").unwrap();
    assert!(matches!(
        observe_target(&anchor, &anchor, &target),
        TreeObservation::NonDirectory
    ));
}

#[test]
#[cfg_attr(target_os = "macos", ignore = "run during native APFS conformance")]
fn native_directory_copy_manifest_tracks_bytes_kinds_empty_directories_and_exact_names() {
    let fixture = Fixture::new();
    fs::create_dir_all(fixture.0.join("tree/empty")).unwrap();
    fs::write(fixture.0.join("tree/Exact"), b"first").unwrap();
    let initial = complete(fixture.observe());
    assert_eq!(initial.manifest.entries().len(), 3);
    assert_eq!(initial.removal_inventory.entries().len(), 3);
    assert_eq!(initial.manifest.entries()[1].path, ["Exact"]);
    assert_eq!(initial.manifest.entries()[2].kind, TreeEntryKind::Directory);

    let path = fixture.0.join("tree/Exact");
    let file = fs::OpenOptions::new().write(true).open(&path).unwrap();
    file.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000))
        .unwrap();
    drop(file);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    assert_eq!(complete(fixture.observe()).manifest, initial.manifest);

    fs::write(&path, b"other").unwrap();
    assert_ne!(complete(fixture.observe()).manifest, initial.manifest);
    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    let different = complete(fixture.observe()).manifest;
    assert_eq!(different.entries()[1].kind, TreeEntryKind::Directory);
    assert_ne!(different, initial.manifest);
}

#[test]
#[cfg_attr(target_os = "macos", ignore = "run during native APFS conformance")]
fn native_directory_copy_rejects_hard_link_and_observed_membership_or_byte_changes() {
    let fixture = Fixture::new();
    let root = fixture.tree();
    fs::create_dir(root.as_path()).unwrap();
    let file = root.as_path().join("file");
    fs::write(&file, b"data").unwrap();
    fs::hard_link(&file, fixture.0.join("alias")).unwrap();
    assert_unsafe(fixture.observe(), &file, UnsafeTreeEntry::MultipleLinks);
    fs::remove_file(fixture.0.join("alias")).unwrap();

    let append = |seen: &Path| {
        if seen == file {
            fs::write(&file, b"changed size").unwrap();
        }
    };
    let anchor = fixture.anchor();
    assert!(matches!(
        observe(anchor.as_path(), &anchor, &root, &mut { append }),
        TreeObservation::Unavailable { path, .. } if path == file
    ));
    let mut change_membership = |seen: &Path| {
        if seen == root.as_path() {
            fs::write(root.as_path().join("late"), b"new").unwrap();
        }
    };
    assert!(matches!(
        observe(anchor.as_path(), &anchor, &root, &mut change_membership),
        TreeObservation::Unavailable { path, .. } if path == root.as_path()
    ));
}

#[test]
#[cfg(target_os = "linux")]
fn native_directory_copy_rejects_tree_moved_out_of_its_declared_parent() {
    let fixture = Fixture::new();
    let target = fixture.path("parent/tree");
    fs::create_dir_all(target.as_path()).unwrap();
    let mut move_parent = |seen: &Path| {
        if seen == target.as_path() {
            fs::rename(fixture.0.join("parent"), fixture.0.join("moved")).unwrap();
            fs::create_dir_all(target.as_path()).unwrap();
        }
    };
    let anchor = fixture.anchor();
    assert!(matches!(
        observe(anchor.as_path(), &anchor, &target, &mut move_parent),
        TreeObservation::Unavailable { .. }
    ));
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use rustix::fs::{CWD, Mode, XattrFlags, fgetxattr_query, mkfifoat, setxattr};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn native_directory_copy_rejects_store_alias_retargeted_before_or_during_observation() {
        let fixture = Fixture::new();
        let alias = fixture.0.join("current-store");
        let original = fixture.0.join("store-a");
        let replacement = fixture.0.join("store-b");
        for store in [&original, &replacement] {
            fs::create_dir_all(store.join("tree")).unwrap();
            fs::write(store.join("tree/payload"), b"equal bytes").unwrap();
        }
        symlink(&original, &alias).unwrap();
        let store_root = resolve_store_root(&alias).unwrap();
        let source = ResolvedPath::new(store_root.as_path().as_path().join("tree")).unwrap();
        let initial = complete(observe_source(&store_root, &source)).manifest;

        let retarget = |store: &Path| {
            fs::remove_file(&alias).unwrap();
            symlink(store, &alias).unwrap();
        };
        retarget(&replacement);
        let rejected_before = observe_source(&store_root, &source);
        assert!(
            matches!(rejected_before, TreeObservation::Unavailable { path, .. } if path == alias)
        );

        retarget(&original);
        let mut visited_root = false;
        let rejected_after = super::super::observe_source_tree(&store_root, &source, &mut |path| {
            if path == source.as_path() {
                visited_root = true;
                retarget(&replacement);
            }
        });
        assert!(visited_root);
        assert!(
            matches!(rejected_after, TreeObservation::Unavailable { path, .. } if path == alias)
        );
        let physical_root = resolve_store_root(&original).unwrap();
        assert_eq!(
            complete(observe_source(&physical_root, &source)).manifest,
            initial
        );
        retarget(&original);
        assert_eq!(
            complete(observe_source(&store_root, &source)).manifest,
            initial
        );
    }

    #[test]
    fn native_directory_copy_accepts_ext4_component_at_the_byte_limit() {
        let fixture = Fixture::new();
        let root = fixture.tree();
        fs::create_dir(root.as_path()).unwrap();
        let valid = format!("{}x", "é".repeat(127));
        fs::write(root.as_path().join(&valid), b"boundary").unwrap();
        let error = fs::write(root.as_path().join(format!("{valid}x")), b"too long").unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::ENAMETOOLONG));
        let observed = complete(fixture.observe());
        assert_eq!(observed.manifest.entries()[1].path, [valid]);
    }

    #[test]
    fn native_directory_copy_rejects_linux_links_special_entries_invalid_names_and_payload() {
        let fixture = Fixture::new();
        let root = fixture.tree();
        fs::create_dir(root.as_path()).unwrap();
        let child = root.as_path().join("entry");
        symlink(fixture.0.as_path(), &child).unwrap();
        assert_unsafe(
            fixture.observe(),
            &child,
            UnsafeTreeEntry::LinkOrReparsePoint,
        );
        fs::remove_file(&child).unwrap();

        mkfifoat(CWD, &child, Mode::RUSR).unwrap();
        assert_unsafe(fixture.observe(), &child, UnsafeTreeEntry::SpecialEntry);
        fs::remove_file(&child).unwrap();

        let invalid = root
            .as_path()
            .join(std::ffi::OsStr::from_bytes(b"name-\xff"));
        fs::write(&invalid, b"data").unwrap();
        assert_unsafe(fixture.observe(), &invalid, UnsafeTreeEntry::InvalidName);
        fs::remove_file(invalid).unwrap();

        fs::write(&child, b"data").unwrap();
        setxattr(
            &child,
            "user.directory-copy",
            b"payload",
            XattrFlags::empty(),
        )
        .unwrap();
        assert_unsafe(fixture.observe(), &child, UnsafeTreeEntry::ExtraPayload);
        fs::remove_file(&child).unwrap();

        fs::create_dir(&child).unwrap();
        setxattr(
            &child,
            "user.directory-copy",
            b"payload",
            XattrFlags::empty(),
        )
        .unwrap();
        assert_unsafe(fixture.observe(), &child, UnsafeTreeEntry::ExtraPayload);
    }

    #[test]
    fn native_directory_copy_rejects_empty_linux_visibility_probe_attribute() {
        let fixture = Fixture::new();
        let root = fixture.tree();
        fs::create_dir(root.as_path()).unwrap();
        let file = root.as_path().join("entry");
        fs::write(&file, b"data").unwrap();
        let attribute = "user.loadout.directory-copy-payload-check";
        let retained = fs::File::open(&file).unwrap();
        assert_eq!(
            fgetxattr_query(&retained, attribute),
            Err(rustix::io::Errno::NODATA)
        );
        complete(fixture.observe());

        setxattr(&file, attribute, b"", XattrFlags::empty()).unwrap();
        assert_eq!(fgetxattr_query(&retained, attribute), Ok(0));
        assert_unsafe(fixture.observe(), &file, UnsafeTreeEntry::ExtraPayload);
    }

    #[test]
    fn native_directory_copy_rejects_unreadable_file_where_permissions_apply() {
        let fixture = Fixture::new();
        let root = fixture.tree();
        fs::create_dir(root.as_path()).unwrap();
        let file = root.as_path().join("entry");
        fs::write(&file, b"data").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o0)).unwrap();
        match fs::File::open(&file) {
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                assert!(
                    matches!(fixture.observe(), TreeObservation::Unavailable { path, source }
                    if path == file && source.kind() == std::io::ErrorKind::PermissionDenied)
                );
            }
            Ok(_) => {
                eprintln!("runner can read an owner-denied file; permission denial is unverified");
                complete(fixture.observe());
            }
            Err(error) => panic!("fixture file open: {error}"),
        }
    }

    #[test]
    #[ignore = "run in a private mount namespace with disposable mount capability"]
    fn native_directory_copy_rejects_same_device_bind_mount() {
        let fixture = Fixture::new();
        let root = fixture.tree();
        let child = root.as_path().join("mounted");
        fs::create_dir_all(&child).unwrap();
        let command = |operation: &str, source: Option<&Path>| {
            let mut cmd = std::process::Command::new(operation);
            if let Some(source) = source {
                cmd.arg("--bind").arg(source);
            }
            assert!(cmd.arg(&child).status().unwrap().success());
        };
        command("mount", Some(&child));
        let observed = fixture.observe();
        command("umount", None);
        assert_unsafe(observed, &child, UnsafeTreeEntry::MountBoundary);
    }
}

#[cfg(windows)]
#[test]
fn native_directory_copy_rejects_ntfs_user_extended_attributes() {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Wdk::Storage::FileSystem::NtSetEaFile;
    use windows_sys::Win32::Foundation::STATUS_SUCCESS;
    use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

    let fixture = Fixture::new();
    fs::create_dir(fixture.tree().as_path()).unwrap();
    let file = fixture.tree().as_path().join("payload");
    fs::write(&file, b"contents").unwrap();
    complete(fixture.observe());

    let handle = fs::OpenOptions::new().write(true).open(&file).unwrap();
    #[repr(align(4))]
    struct AlignedEa([u8; 14]);
    // FILE_FULL_EA_INFORMATION with no next entry, a four-byte name and a one-byte value.
    let ea = AlignedEa([0, 0, 0, 0, 0, 4, 1, 0, b'T', b'E', b'S', b'T', 0, 1]);
    let mut status = IO_STATUS_BLOCK::default();
    // SAFETY: The handle, aligned record and status buffer remain valid for the synchronous call.
    let result = unsafe {
        NtSetEaFile(
            handle.as_raw_handle().cast(),
            &mut status,
            ea.0.as_ptr().cast(),
            ea.0.len() as u32,
        )
    };
    assert_eq!(result, STATUS_SUCCESS, "NtSetEaFile returned {result:#x}");
    drop(handle);
    assert_unsafe(fixture.observe(), &file, UnsafeTreeEntry::ExtraPayload);
}

#[cfg(windows)]
#[test]
#[cfg_attr(target_os = "macos", ignore = "run during native APFS conformance")]
fn native_directory_copy_rejects_ntfs_case_alias_stream_sharing_denial_and_junction() {
    use std::os::windows::fs::OpenOptionsExt;

    let fixture = Fixture::new();
    fs::create_dir(fixture.tree().as_path()).unwrap();
    let alias = fixture.path("TREE");
    assert_unsafe(
        observe_target(&fixture.anchor(), &fixture.anchor(), &alias),
        alias.as_path(),
        UnsafeTreeEntry::NameAlias,
    );

    let file = fixture.0.join("tree/payload");
    fs::write(&file, b"contents").unwrap();
    let denied = fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(&file)
        .unwrap();
    assert!(matches!(fixture.observe(), TreeObservation::Unavailable { path, .. } if path == file));
    drop(denied);
    fs::write(file.with_file_name("payload:extra"), b"extra").unwrap();
    assert_unsafe(fixture.observe(), &file, UnsafeTreeEntry::ExtraPayload);
    fs::remove_file(file).unwrap();

    let referent = fixture.0.join("outside");
    let junction = fixture.0.join("tree").join("junction");
    fs::create_dir(&referent).unwrap();
    let status = std::process::Command::new("cmd.exe")
        .current_dir(&fixture.0)
        .args(["/d", "/c", "mklink", "/J"])
        .arg(&junction)
        .arg(&referent)
        .status()
        .unwrap();
    assert!(status.success());
    let observed = fixture.observe();
    fs::remove_dir(&junction).unwrap();
    assert_unsafe(observed, &junction, UnsafeTreeEntry::LinkOrReparsePoint);
}

#[cfg(target_os = "macos")]
#[test]
#[ignore = "run during native APFS conformance"]
fn native_directory_copy_rejects_apfs_symlinks_and_additional_payload() {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let fixture = Fixture::new();
    let root = fixture.tree();
    fs::create_dir(root.as_path()).unwrap();
    let entry = root.as_path().join("entry");
    std::os::unix::fs::symlink(&fixture.0, &entry).unwrap();
    assert_unsafe(
        fixture.observe(),
        &entry,
        UnsafeTreeEntry::LinkOrReparsePoint,
    );
    fs::remove_file(&entry).unwrap();

    fn set_payload(path: &Path, name: &std::ffi::CStr) {
        let path = CString::new(path.as_os_str().as_bytes()).unwrap();
        let value = b"additional payload";
        // SAFETY: The path, attribute name, and value buffer remain valid for the call.
        let result = unsafe {
            libc::setxattr(
                path.as_ptr(),
                name.as_ptr(),
                value.as_ptr().cast(),
                value.len(),
                0,
                libc::XATTR_NOFOLLOW,
            )
        };
        assert_eq!(result, 0, "{}", std::io::Error::last_os_error());
    }

    fs::write(&entry, b"primary").unwrap();
    set_payload(&entry, c"com.apple.ResourceFork");
    assert_unsafe(fixture.observe(), &entry, UnsafeTreeEntry::ExtraPayload);
    fs::remove_file(&entry).unwrap();

    fs::create_dir(&entry).unwrap();
    set_payload(&entry, c"org.loadout.directory-copy-probe");
    assert_unsafe(fixture.observe(), &entry, UnsafeTreeEntry::ExtraPayload);
}
