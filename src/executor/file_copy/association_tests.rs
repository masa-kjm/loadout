//! Native fixtures for association changes at File Copy mutation boundaries.

use std::error::Error;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use super::*;
use crate::domain::file_copy::ResolvedFileCopy;
use crate::domain::file_link::ResolvedFileLink;
use crate::domain::ids::FullyQualifiedResourceId;
use crate::domain::known::{KnownFileCopy, KnownFileLink};
use crate::domain::path_claims::{ClaimContext, FileClaim, FileClaimKind, ProtectedClaim};
use crate::domain::paths::{ResolvedPath, SourceRelativePath};
use crate::executor::MutationGuard;
use crate::inspection::source::{resolve_store_root, verify_regular_source};
use crate::test_support::{ExecutionBoundary, ExecutionHookGuard, on_execution_boundary_after};

const OLD_BYTES: &[u8] = b"old owned bytes\n";
const SOURCE_BYTES: &[u8] = b"new source bytes\n";
const MARKER_BYTES: &[u8] = b"external entry\n";

#[derive(Clone, Copy)]
enum Operation {
    Create,
    Replace,
    Relocate,
    Remove,
    LinkToCopy,
    CopyToLink,
}

#[derive(Clone, Copy)]
enum Rebinding {
    Tree,
    Store,
}

#[derive(Clone, Copy)]
enum Entry {
    Missing,
    Empty,
    Owned,
    Staged,
    Link,
}

struct Fixture {
    root: PathBuf,
    home: ResolvedPath,
    source: VerifiedSource,
    target: ResolvedPath,
    old_target: ResolvedPath,
    temporary: ResolvedPath,
    action: PlannedResourceAction,
    recorded: RecordedAction,
}

impl Fixture {
    fn new(operation: Operation) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "loadout-copy-association-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        ));
        fs::create_dir(&root).unwrap();
        let root = ResolvedPath::from_platform_canonicalized(fs::canonicalize(root).unwrap())
            .unwrap()
            .as_path()
            .to_owned();
        for directory in [
            "home/new",
            "home/old",
            "home/competing/tree",
            "store",
            "protected",
        ] {
            fs::create_dir_all(root.join(directory)).unwrap();
        }
        fs::write(root.join("home/competing/tree/marker"), MARKER_BYTES).unwrap();
        fs::write(root.join("protected/marker"), MARKER_BYTES).unwrap();
        fs::write(root.join("store/source"), SOURCE_BYTES).unwrap();
        let source = verify_regular_source(
            &resolve_store_root(&root.join("store")).unwrap(),
            &SourceRelativePath::parse("source").unwrap(),
        )
        .unwrap();
        let home = ResolvedPath::new(root.join("home")).unwrap();
        let target = ResolvedPath::new(root.join("home/new/config")).unwrap();
        let old_target = if matches!(operation, Operation::Relocate) {
            ResolvedPath::new(root.join("home/old/config")).unwrap()
        } else {
            target.clone()
        };
        let temporary = ResolvedPath::new(root.join("home/new/staged")).unwrap();
        let (action, mut recorded) =
            Self::plan(operation, &source, &target, &old_target, &temporary);
        recorded.mark_running().unwrap();
        Self {
            root,
            home,
            source,
            target,
            old_target,
            temporary,
            action,
            recorded,
        }
    }

    fn plan(
        operation: Operation,
        source: &VerifiedSource,
        target: &ResolvedPath,
        old_target: &ResolvedPath,
        temporary: &ResolvedPath,
    ) -> (PlannedResourceAction, RecordedAction) {
        let resource_id = FullyQualifiedResourceId::parse("base/config").unwrap();
        let desired = ResolvedFileCopy::new(
            resource_id.clone(),
            source.path().clone(),
            target.clone(),
            fingerprint_regular_file(source.path()).unwrap(),
        )
        .unwrap();
        let link =
            ResolvedFileLink::new(resource_id.clone(), source.path().clone(), target.clone())
                .unwrap();
        let action = match operation {
            Operation::Create => PlannedFileCopyAction::Create { desired },
            Operation::LinkToCopy => {
                super::tests::create_file_link(source.path().as_path(), target.as_path()).unwrap();
                let action = PlannedEffectHandoff::new(
                    KnownFileLink::from_resolved(&link).into(),
                    desired.into(),
                )
                .unwrap();
                let recorded =
                    RecordedAction::replace_effect(&action, Some(temporary.clone())).unwrap();
                return (PlannedResourceAction::ReplaceEffect(action), recorded);
            }
            Operation::Replace
            | Operation::Relocate
            | Operation::Remove
            | Operation::CopyToLink => {
                fs::write(old_target, OLD_BYTES).unwrap();
                let previous = KnownFileCopy::new(
                    resource_id,
                    source.path().clone(),
                    old_target.clone(),
                    fingerprint_regular_file(old_target).unwrap(),
                )
                .unwrap();
                match operation {
                    Operation::Replace => PlannedFileCopyAction::Replace { desired, previous },
                    Operation::Relocate => PlannedFileCopyAction::Relocate { desired, previous },
                    Operation::Remove => PlannedFileCopyAction::Remove { previous },
                    Operation::CopyToLink => {
                        let action =
                            PlannedEffectHandoff::new(previous.into(), link.into()).unwrap();
                        let recorded = RecordedAction::replace_effect(&action, None).unwrap();
                        return (PlannedResourceAction::ReplaceEffect(action), recorded);
                    }
                    _ => unreachable!(),
                }
            }
        };
        let recorded = if matches!(operation, Operation::Remove) {
            RecordedAction::copy_removal(&action).unwrap()
        } else {
            RecordedAction::copy(&action, temporary.clone()).unwrap()
        };
        (PlannedResourceAction::FileCopy(action), recorded)
    }

    fn executor(&self) -> FileCopyExecutor {
        let tree = FileClaim {
            resource_id: FullyQualifiedResourceId::parse("base/competing").unwrap(),
            kind: FileClaimKind::Tree,
            path: ResolvedPath::new(self.root.join("home/competing/tree")).unwrap(),
        };
        let file = |path: &ResolvedPath, kind| FileClaim {
            resource_id: self.recorded.resource_id().clone(),
            kind,
            path: path.clone(),
        };
        let store = self.root.join("protected");
        let mut claims = ClaimContext {
            declared_home: self.home.clone(),
            canonical_home: self.home.clone(),
            files: [
                tree,
                file(&self.target, FileClaimKind::Target),
                file(&self.old_target, FileClaimKind::Target),
            ]
            .into(),
            protected: [ProtectedClaim {
                lexical: Some(ResolvedPath::new(&store).unwrap()),
                declared: store,
                directory: true,
                store: true,
            }]
            .into(),
        };
        if let Some(temporary) = self.recorded.temporary_path() {
            claims
                .files
                .insert(file(temporary, FileClaimKind::Temporary));
        }
        let guard = MutationGuard::for_action(&claims, &self.recorded);
        for claim in claims.files.iter().filter(|claim| !claim.kind.tree()) {
            guard.check(&claim.path).unwrap();
        }
        let executor = FileCopyExecutor::new(self.home.as_path())
            .unwrap()
            .with_mutation_guard(guard);
        executor
            .preflight(&self.action, Some(&self.source))
            .unwrap();
        executor
    }

    fn execute(&self, executor: &FileCopyExecutor) -> Result<(), Box<dyn Error>> {
        match &self.action {
            PlannedResourceAction::FileCopy(action) => match action {
                PlannedFileCopyAction::Create { .. } => {
                    executor.execute_create(action, &self.recorded, &self.source)?
                }
                PlannedFileCopyAction::Replace { .. } => {
                    executor.execute_replace(action, &self.recorded, &self.source)?
                }
                PlannedFileCopyAction::Relocate { .. } => {
                    executor.execute_relocate(action, &self.recorded, &self.source)?
                }
                PlannedFileCopyAction::Remove { .. } => executor.execute_remove(action)?,
                _ => unreachable!(),
            },
            PlannedResourceAction::ReplaceEffect(action) => match action.final_effect() {
                ResolvedResource::FileCopy(_) => {
                    executor.execute_link_to_copy_handoff(action, &self.recorded, &self.source)?
                }
                ResolvedResource::FileLink(_) => {
                    executor.execute_copy_to_link_handoff(action, &self.recorded, &self.source)?
                }
                _ => unreachable!(),
            },
            _ => unreachable!(),
        }
        Ok(())
    }

    fn rebind(&self, skipped_checks: usize, rebinding: Rebinding) -> ExecutionHookGuard {
        let root = self.root.clone();
        on_execution_boundary_after(
            ExecutionBoundary::BeforeMutationGuardCheck,
            skipped_checks,
            move || match rebinding {
                Rebinding::Tree => {
                    fs::rename(root.join("home/competing"), root.join("moved"))?;
                    fs::write(root.join("home/competing"), MARKER_BYTES)
                }
                Rebinding::Store => {
                    fs::rename(root.join("protected"), root.join("moved"))?;
                    directory_link(&root.join("home/new"), &root.join("protected"))
                }
            },
        )
    }

    fn assert_blocked(
        &self,
        error: impl fmt::Display,
        operand: &ResolvedPath,
        rebinding: Rebinding,
    ) {
        let (conflicting_path, reason) = match rebinding {
            Rebinding::Tree => {
                assert_eq!(
                    fs::read(self.root.join("home/competing")).unwrap(),
                    MARKER_BYTES
                );
                assert_eq!(
                    fs::read(self.root.join("moved/tree/marker")).unwrap(),
                    MARKER_BYTES
                );
                (self.root.join("home/competing/tree"), "Unavailable")
            }
            Rebinding::Store => {
                assert_eq!(
                    fs::read_link(self.root.join("protected")).unwrap(),
                    self.root.join("home/new")
                );
                assert_eq!(
                    fs::read(self.root.join("moved/marker")).unwrap(),
                    MARKER_BYTES
                );
                (self.root.join("protected"), "Overlap")
            }
        };
        let conflicting_path = ResolvedPath::new(conflicting_path).unwrap();
        let diagnosis = error.to_string();
        assert!(
            diagnosis.contains(&format!(
                "Directory Copy disjointness check for {} against {}: {reason}",
                operand.as_path().display(),
                conflicting_path.as_path().display(),
            )),
            "{diagnosis}"
        );
        assert_eq!(fs::read(self.source.path()).unwrap(), SOURCE_BYTES);
    }

    fn assert_entry(&self, path: &ResolvedPath, expected: Entry) {
        match expected {
            Entry::Missing => assert_eq!(
                fs::symlink_metadata(path).unwrap_err().kind(),
                io::ErrorKind::NotFound
            ),
            Entry::Empty | Entry::Owned | Entry::Staged => {
                let bytes = match expected {
                    Entry::Empty => b"",
                    Entry::Owned => OLD_BYTES,
                    Entry::Staged => SOURCE_BYTES,
                    _ => unreachable!(),
                };
                assert!(fs::symlink_metadata(path).unwrap().is_file());
                assert_eq!(fs::read(path).unwrap(), bytes);
            }
            Entry::Link => assert_eq!(fs::read_link(path).unwrap(), self.source.path().as_path()),
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[cfg(unix)]
fn directory_link(source: &Path, target: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(source, target)
}

#[cfg(windows)]
fn directory_link(source: &Path, target: &Path) -> io::Result<()> {
    std::os::windows::fs::symlink_dir(source, target)
}

#[derive(Clone, Copy)]
enum Operand {
    Temporary,
    Final,
    Old,
}

fn reject_at(
    operation: Operation,
    skipped_checks: usize,
    operand: Operand,
    rebinding: Rebinding,
    target: Entry,
    temporary: Entry,
) {
    let fixture = Fixture::new(operation);
    let executor = fixture.executor();
    let _hook = fixture.rebind(skipped_checks, rebinding);
    let error = fixture.execute(&executor).unwrap_err();
    let path = match operand {
        Operand::Temporary => &fixture.temporary,
        Operand::Final => &fixture.target,
        Operand::Old => &fixture.old_target,
    };
    fixture.assert_blocked(error, path, rebinding);
    fixture.assert_entry(&fixture.target, target);
    fixture.assert_entry(&fixture.temporary, temporary);
    if matches!(operation, Operation::Relocate) {
        fixture.assert_entry(&fixture.old_target, Entry::Owned);
    }
}

// Copy staging checks exclusive creation first and the retained file again before writing.
// No-replace publication checks the temporary and then the final operand.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "requires a disposable nodev APFS fixture"
)]
fn create_rechecks_staging_write_and_both_publication_operands() {
    use Entry::{Empty, Missing, Staged};
    use Operand::{Final, Temporary};
    use Rebinding::{Store, Tree};
    reject_at(Operation::Create, 0, Temporary, Store, Missing, Missing);
    reject_at(Operation::Create, 1, Temporary, Tree, Missing, Empty);
    reject_at(Operation::Create, 2, Temporary, Store, Missing, Staged);
    reject_at(Operation::Create, 3, Final, Tree, Missing, Staged);
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "requires a disposable nodev APFS fixture"
)]
fn replace_rechecks_old_target_and_both_publication_operands() {
    use Entry::{Missing, Owned, Staged};
    use Operand::{Final, Temporary};
    use Rebinding::{Store, Tree};
    reject_at(Operation::Replace, 2, Final, Tree, Owned, Staged);
    reject_at(Operation::Replace, 3, Temporary, Store, Missing, Staged);
    reject_at(Operation::Replace, 4, Final, Tree, Missing, Staged);
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "requires a disposable nodev APFS fixture"
)]
fn relocate_rechecks_both_publication_operands_and_old_target_removal() {
    use Entry::{Missing, Staged};
    use Operand::{Final, Old, Temporary};
    use Rebinding::{Store, Tree};
    reject_at(Operation::Relocate, 2, Temporary, Store, Missing, Staged);
    reject_at(Operation::Relocate, 3, Final, Tree, Missing, Staged);
    reject_at(Operation::Relocate, 4, Old, Tree, Staged, Missing);
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "requires a disposable nodev APFS fixture"
)]
fn remove_rechecks_the_owned_target() {
    reject_at(
        Operation::Remove,
        0,
        Operand::Final,
        Rebinding::Tree,
        Entry::Owned,
        Entry::Missing,
    );
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "requires a disposable nodev APFS fixture"
)]
fn handoffs_recheck_the_old_effect_and_final_publication() {
    use Entry::{Link, Missing, Owned, Staged};
    use Operand::{Final, Temporary};
    use Rebinding::{Store, Tree};
    reject_at(Operation::LinkToCopy, 2, Final, Tree, Link, Staged);
    reject_at(Operation::LinkToCopy, 3, Temporary, Store, Missing, Staged);
    reject_at(Operation::LinkToCopy, 4, Final, Tree, Missing, Staged);
    reject_at(Operation::CopyToLink, 0, Final, Tree, Owned, Missing);
    reject_at(Operation::CopyToLink, 1, Final, Tree, Missing, Missing);
    #[cfg(windows)]
    reject_at(Operation::CopyToLink, 2, Final, Tree, Entry::Empty, Missing);
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "requires a disposable nodev APFS fixture"
)]
fn cleanup_rechecks_disjointness_before_removing_the_recorded_temporary() {
    for rebinding in [Rebinding::Tree, Rebinding::Store] {
        let mut fixture = Fixture::new(Operation::Replace);
        fs::write(&fixture.temporary, SOURCE_BYTES).unwrap();
        fs::write(fixture.root.join("home/new/unrelated"), MARKER_BYTES).unwrap();
        fixture.recorded.mark_temporary_staged().unwrap();
        let executor = fixture.executor();
        let hook = fixture.rebind(0, rebinding);

        let error = executor
            .cleanup_recorded_temporary(&fixture.recorded)
            .unwrap_err();
        fixture.assert_blocked(error, &fixture.temporary, rebinding);
        fixture.assert_entry(&fixture.target, Entry::Owned);
        fixture.assert_entry(&fixture.temporary, Entry::Staged);
        drop(hook);

        match rebinding {
            Rebinding::Tree => {
                let declared = fixture.root.join("home/competing");
                fs::remove_file(&declared).unwrap();
                fs::rename(fixture.root.join("moved"), declared).unwrap();
            }
            Rebinding::Store => {
                let declared = fixture.root.join("protected");
                #[cfg(unix)]
                fs::remove_file(&declared).unwrap();
                #[cfg(windows)]
                fs::remove_dir(&declared).unwrap();
                fs::rename(fixture.root.join("moved"), declared).unwrap();
            }
        }
        executor
            .cleanup_recorded_temporary(&fixture.recorded)
            .unwrap();
        fixture.assert_entry(&fixture.temporary, Entry::Missing);
        fixture.assert_entry(&fixture.target, Entry::Owned);
        assert_eq!(
            fs::read(fixture.root.join("home/new/unrelated")).unwrap(),
            MARKER_BYTES
        );
    }
}
