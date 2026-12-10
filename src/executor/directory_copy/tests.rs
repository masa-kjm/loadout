use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use super::*;
use crate::inspection::source::resolve_store_root;
use crate::test_support::{ExecutionBoundary, forbid_mutation, on_execution_boundary};

struct Fixture {
    root: PathBuf,
    home: ResolvedPath,
    store: PhysicalStoreRoot,
    source: ResolvedPath,
    target: ResolvedPath,
    temporary: ResolvedPath,
    fingerprint: TreeFingerprint,
}

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "loadout-tree-execution-{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        ));
        fs::create_dir_all(root.join("store/source/empty")).unwrap();
        fs::create_dir(root.join("home")).unwrap();
        fs::write(root.join("store/source/payload"), "managed bytes").unwrap();
        let home =
            ResolvedPath::from_platform_canonicalized(fs::canonicalize(root.join("home")).unwrap())
                .unwrap();
        let store = resolve_store_root(&root.join("store")).unwrap();
        let source = ResolvedPath::new(store.as_path().as_path().join("source")).unwrap();
        let target = ResolvedPath::new(home.as_path().join("target")).unwrap();
        let temporary = ResolvedPath::new(home.as_path().join("temporary")).unwrap();
        let TreeObservation::Complete(observed) = observe_source(&store, &source) else {
            panic!("expected Source tree on a supported native fixture filesystem")
        };
        let fingerprint = observed.manifest.fingerprint().clone();
        Self {
            root,
            home,
            store,
            source,
            target,
            temporary,
            fingerprint,
        }
    }

    fn executor(&self) -> TreeExecutor<'_> {
        TreeExecutor::new(&self.home, &self.home)
    }

    fn stage(&self) -> CompleteTree {
        self.executor()
            .stage(
                &self.store,
                &self.source,
                &self.temporary,
                &self.fingerprint,
                || Ok(()),
            )
            .unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.root).unwrap();
    }
}

#[test]
fn native_directory_copy_stages_publishes_and_withdraws_through_retained_parent() {
    let fixture = Fixture::new();
    let executor = fixture.executor();
    {
        let _guard = forbid_mutation();
        executor
            .require_capabilities(&fixture.target, TreeCapability::StageAndPublish)
            .unwrap();
        executor.require_missing(&fixture.target).unwrap();
        assert_eq!(fs::read_dir(fixture.home.as_path()).unwrap().count(), 0);
    }

    let staged = fixture.stage();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        for (name, mode) in [("", 0o700), ("empty", 0o700), ("payload", 0o600)] {
            assert_eq!(
                fs::metadata(fixture.temporary.as_path().join(name))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o7777,
                mode
            );
        }
    }
    executor
        .publish(
            &fixture.temporary,
            &fixture.target,
            &fixture.fingerprint,
            &staged,
            |_| Ok(()),
        )
        .unwrap();
    drop(staged);

    let tree = executor
        .require_tree(&fixture.target, &fixture.fingerprint)
        .unwrap();
    executor
        .require_removal_inventory(&fixture.target, &tree)
        .unwrap();
    executor
        .remove(&fixture.target, tree, false, |_| Ok(()))
        .unwrap();
    executor.sync_missing(&fixture.target).unwrap();

    assert!(
        fs::read_dir(fixture.home.as_path())
            .unwrap()
            .next()
            .is_none()
    );
    assert_eq!(
        fs::read(fixture.source.as_path().join("payload")).unwrap(),
        b"managed bytes"
    );
}

#[test]
fn native_directory_copy_no_replace_preserves_a_late_empty_directory() {
    let fixture = Fixture::new();
    let executor = fixture.executor();
    let staged = fixture.stage();
    let late_target = fixture.target.as_path().to_owned();
    let _hook = on_execution_boundary(ExecutionBoundary::AfterFinalRecheck, move || {
        fs::create_dir(late_target)
    });
    let failure = executor.publish(
        &fixture.temporary,
        &fixture.target,
        &fixture.fingerprint,
        &staged,
        |_| Ok(()),
    );
    assert!(matches!(
        failure,
        Err(TreeExecutionError::Filesystem { source, .. }) if source.kind() == io::ErrorKind::AlreadyExists
    ));
    assert!(
        fs::read_dir(fixture.target.as_path())
            .unwrap()
            .next()
            .is_none()
    );
    executor
        .verify_staged(&fixture.temporary, &fixture.fingerprint, &staged)
        .unwrap();
}

#[test]
fn native_directory_copy_removal_rejects_an_addition_at_the_immediate_guard() {
    let fixture = Fixture::new();
    let executor = fixture.executor();
    let staged = fixture.stage();
    let addition = fixture.temporary.as_path().join("operator-entry");
    let mut inject = true;
    let result = executor.remove(&fixture.temporary, staged, true, |first| {
        if !first && std::mem::take(&mut inject) {
            fs::write(&addition, "personal bytes").unwrap();
        }
        Ok(())
    });
    assert!(matches!(
        result,
        Err(TreeExecutionError::Proof {
            requirement: "directory membership differs from the remaining removal inventory",
            ..
        })
    ));
    assert_eq!(fs::read(&addition).unwrap(), b"personal bytes");
    assert!(fixture.temporary.as_path().join("empty").is_dir());
    assert_eq!(
        fs::read(fixture.temporary.as_path().join("payload")).unwrap(),
        b"managed bytes"
    );
}

#[test]
fn native_directory_copy_rechecks_removal_bytes_after_both_guards() {
    for (guarded_temporary, change_on_first_guard) in [(false, false), (true, false), (true, true)]
    {
        let mut fixture = Fixture::new();
        fs::remove_dir(fixture.source.as_path().join("empty")).unwrap();
        let TreeObservation::Complete(source) = observe_source(&fixture.store, &fixture.source)
        else {
            panic!("expected a complete Source tree");
        };
        fixture.fingerprint = source.manifest.fingerprint().clone();
        let executor = fixture.executor();
        let staged = fixture.stage();
        let file = fixture.temporary.as_path().join("payload");
        let result = executor.remove(&fixture.temporary, staged, guarded_temporary, |first| {
            if first == change_on_first_guard {
                fs::write(&file, "personal bytes").unwrap();
            }
            Ok(())
        });
        assert!(matches!(
            result,
            Err(TreeExecutionError::Proof {
                requirement: "inventoried file contents changed",
                ..
            })
        ));
        assert_eq!(fs::read(file).unwrap(), b"personal bytes");
    }
}

#[test]
fn native_directory_copy_rejects_a_child_edit_during_the_publication_guard() {
    let fixture = Fixture::new();
    let executor = fixture.executor();
    let staged = fixture.stage();
    let file = fixture.temporary.as_path().join("payload");
    let result = executor.publish(
        &fixture.temporary,
        &fixture.target,
        &fixture.fingerprint,
        &staged,
        |validate_source| {
            if !validate_source {
                fs::write(&file, "personal bytes").unwrap();
            }
            Ok(())
        },
    );
    assert!(
        matches!(
            result,
            Err(TreeExecutionError::Proof {
                requirement: "whole-tree fingerprint changed",
                ..
            })
        ),
        "{result:?}"
    );
    assert_eq!(fs::read(file).unwrap(), b"personal bytes");
    executor.require_missing(&fixture.target).unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn native_directory_copy_rejects_an_equivalent_substituted_root() {
    let fixture = Fixture::new();
    let executor = fixture.executor();
    let staged = fixture.stage();
    let moved = fixture.home.as_path().join("moved");
    fs::rename(fixture.temporary.as_path(), &moved).unwrap();
    fs::create_dir_all(fixture.temporary.as_path().join("empty")).unwrap();
    fs::write(fixture.temporary.as_path().join("payload"), "managed bytes").unwrap();
    executor
        .require_tree(&fixture.temporary, &fixture.fingerprint)
        .unwrap();
    assert!(matches!(
        executor.verify_staged(&fixture.temporary, &fixture.fingerprint, &staged),
        Err(TreeExecutionError::StagedSubstituted { .. })
    ));
    assert!(moved.join("payload").exists());
    executor.require_missing(&fixture.target).unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn native_directory_copy_checks_staged_association_before_writing_file_data() {
    let fixture = Fixture::new();
    let executor = fixture.executor();
    let moved = fixture.root.join("moved-temporary");
    let staged_file = fixture.temporary.as_path().join("payload");
    let result = executor.stage(
        &fixture.store,
        &fixture.source,
        &fixture.temporary,
        &fixture.fingerprint,
        || {
            if staged_file.exists() {
                fs::rename(fixture.temporary.as_path(), &moved).unwrap();
                fs::create_dir_all(fixture.temporary.as_path().join("empty")).unwrap();
                fs::write(&staged_file, "operator bytes").unwrap();
            }
            Ok(())
        },
    );
    assert!(result.is_err());
    assert_eq!(fs::read(&staged_file).unwrap(), b"operator bytes");
    assert_eq!(fs::metadata(moved.join("payload")).unwrap().len(), 0);
}
