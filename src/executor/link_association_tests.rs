use std::fs;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use super::MutationGuard;
use super::directory_link::DirectoryLinkExecutor;
use super::file_link::FileLinkExecutor;
use crate::domain::directory_link::ResolvedDirectoryLink;
use crate::domain::file_link::ResolvedFileLink;
use crate::domain::ids::FullyQualifiedResourceId;
use crate::domain::known::{KnownDirectoryLink, KnownFileLink};
use crate::domain::path_claims::{ClaimContext, FileClaim, FileClaimKind, ProtectedClaim};
use crate::domain::paths::{ResolvedPath, SourceRelativePath};
use crate::domain::plan::{PlannedAction, PlannedDirectoryLinkAction};
use crate::inspection::source::{
    resolve_store_root, verify_directory_source_for_execution, verify_regular_source,
};
use crate::state::operation::RecordedAction;
use crate::test_support::{
    ExecutionBoundary::BeforeMutationGuardCheck, ExecutionHookGuard, on_execution_boundary_after,
};

#[derive(Clone, Copy, Debug)]
enum Effect {
    File,
    Directory,
}

const EFFECTS: [Effect; 2] = [Effect::File, Effect::Directory];

#[derive(Clone, Copy, Debug)]
enum Action {
    Create,
    Remove,
    Relocate,
    Replace,
}

struct Fixture {
    root: ResolvedPath,
    effect: Effect,
}

impl Fixture {
    fn new(effect: Effect) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let unique = NEXT.fetch_add(1, Ordering::Relaxed);
        let time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temporary_root = std::env::temp_dir().join(format!(
            "loadout-link-association-{}-{time}-{unique}",
            std::process::id()
        ));
        fs::create_dir(&temporary_root).unwrap();
        let root =
            ResolvedPath::from_platform_canonicalized(fs::canonicalize(temporary_root).unwrap())
                .unwrap();
        let fixture = Self { root, effect };
        for directory in ["home/active", "home/other/tree", "protected", "store"] {
            fs::create_dir_all(fixture.path(directory).as_path()).unwrap();
        }
        for (name, contents) in [("one", "old source"), ("two", "new source")] {
            let source = fixture.source_path(name);
            match effect {
                Effect::File => fs::write(source.as_path(), contents).unwrap(),
                Effect::Directory => {
                    fs::create_dir(source.as_path()).unwrap();
                    fs::write(source.as_path().join("payload"), contents).unwrap();
                }
            }
        }
        fixture
    }

    fn path(&self, relative: &str) -> ResolvedPath {
        ResolvedPath::new(self.root.as_path().join(relative)).unwrap()
    }

    fn source_path(&self, name: &str) -> ResolvedPath {
        self.path(&format!("store/{name}"))
    }

    fn old_path(&self) -> ResolvedPath {
        self.path("home/active/first")
    }

    fn new_path(&self) -> ResolvedPath {
        self.path("home/active/second")
    }

    fn temporary_path(&self) -> ResolvedPath {
        self.path("home/active/staged")
    }

    fn file(&self, source: &str, target: ResolvedPath) -> ResolvedFileLink {
        ResolvedFileLink::new(
            FullyQualifiedResourceId::parse("base/linked").unwrap(),
            self.source_path(source),
            target,
        )
        .unwrap()
    }

    fn directory(&self, source: &str, target: ResolvedPath) -> ResolvedDirectoryLink {
        ResolvedDirectoryLink::new(
            FullyQualifiedResourceId::parse("base/linked").unwrap(),
            self.source_path(source),
            target,
        )
        .unwrap()
    }

    fn guard(&self, record: &RecordedAction) -> MutationGuard {
        let id = record.resource_id().clone();
        let protected = self.path("protected");
        let home = self.path("home");
        let mut claims = ClaimContext {
            canonical_home: home.clone(),
            declared_home: home,
            files: [
                FileClaim {
                    resource_id: id.clone(),
                    path: record.target_path().clone(),
                    kind: FileClaimKind::Target,
                },
                FileClaim {
                    resource_id: FullyQualifiedResourceId::parse("base/tree").unwrap(),
                    path: self.path("home/other/tree"),
                    kind: FileClaimKind::Tree,
                },
            ]
            .into(),
            protected: [ProtectedClaim {
                declared: protected.as_path().to_owned(),
                lexical: Some(protected),
                directory: true,
                store: true,
            }]
            .into(),
        };
        if let Some(facts) = record.relocation_facts() {
            claims.files.insert(FileClaim {
                resource_id: id.clone(),
                path: facts.old_target_path().clone(),
                kind: FileClaimKind::Target,
            });
        }
        if let Some(old) = record
            .directory_link_facts()
            .and_then(|facts| facts.old_effect().cloned())
        {
            claims.files.insert(FileClaim {
                resource_id: id.clone(),
                path: old.target_path().clone(),
                kind: FileClaimKind::Target,
            });
        }
        if let Some(path) = record.temporary_path() {
            claims.files.insert(FileClaim {
                resource_id: id,
                path: path.clone(),
                kind: FileClaimKind::Temporary,
            });
        }
        let guard = MutationGuard::for_action(&claims, record);
        for claim in &claims.files {
            if claim.resource_id == *record.resource_id() {
                guard.check(&claim.path).unwrap();
            }
        }
        guard
    }

    fn file_action(&self, action: Action) -> (PlannedAction, RecordedAction) {
        let previous = KnownFileLink::from_resolved(&self.file("one", self.old_path()));
        let (plan, mut record) = match action {
            Action::Create => {
                let action = PlannedAction::create_link(self.file("one", self.old_path()));
                let record = RecordedAction::from_action(&action).unwrap();
                (action, record)
            }
            Action::Remove => {
                let action = PlannedAction::remove_link(previous);
                let record = RecordedAction::from_action(&action).unwrap();
                (action, record)
            }
            Action::Relocate => {
                let action =
                    PlannedAction::relocate_link(self.file("two", self.new_path()), previous)
                        .unwrap();
                let record = RecordedAction::relocate_link(&action).unwrap();
                (action, record)
            }
            Action::Replace => {
                let action =
                    PlannedAction::replace_link(self.file("two", self.old_path()), previous)
                        .unwrap();
                let record = RecordedAction::replace_link(&action, self.temporary_path()).unwrap();
                (action, record)
            }
        };
        record.mark_running().unwrap();
        (plan, record)
    }

    fn execute_file(
        &self,
        action: Action,
        change: Option<(ClaimChange, usize)>,
    ) -> Result<(), String> {
        let (plan, record) = self.file_action(action);
        let executor = FileLinkExecutor::new(self.path("home").as_path())
            .unwrap()
            .with_mutation_guard(self.guard(&record));
        let store = resolve_store_root(self.path("store").as_path()).unwrap();
        let source = |name| {
            verify_regular_source(&store, &SourceRelativePath::parse(name).unwrap()).unwrap()
        };

        match action {
            Action::Create => {
                let verified = source("one");
                executor.preflight_create(&plan, &verified).unwrap();
                let _hook = change.map(|(claim, skipped)| self.rebind(claim, skipped));
                executor
                    .execute_create(&plan, &verified)
                    .map_err(|error| error.to_string())
            }
            Action::Remove => {
                executor.preflight_remove(&plan).unwrap();
                let _hook = change.map(|(claim, skipped)| self.rebind(claim, skipped));
                executor
                    .execute_remove(&plan)
                    .map_err(|error| error.to_string())
            }
            Action::Relocate => {
                let verified = source("two");
                executor.preflight_relocate(&plan, &verified).unwrap();
                let _hook = change.map(|(claim, skipped)| self.rebind(claim, skipped));
                executor
                    .execute_relocate(&plan, &record, &verified)
                    .map_err(|error| error.to_string())
            }
            Action::Replace => {
                let verified = source("two");
                executor.preflight_replace(&plan, &verified).unwrap();
                let _hook = change.map(|(claim, skipped)| self.rebind(claim, skipped));
                executor
                    .execute_replace(&plan, &record, &verified)
                    .map_err(|error| error.to_string())
            }
        }
    }

    fn directory_action(&self, action: Action) -> (PlannedDirectoryLinkAction, RecordedAction) {
        let previous = KnownDirectoryLink::from_resolved(&self.directory("one", self.old_path()));
        let plan = match action {
            Action::Create => PlannedDirectoryLinkAction::Create {
                desired: self.directory("one", self.old_path()),
                superseded: None,
            },
            Action::Remove => PlannedDirectoryLinkAction::Remove { previous },
            Action::Relocate => PlannedDirectoryLinkAction::Relocate {
                desired: self.directory("two", self.new_path()),
                previous,
            },
            Action::Replace => PlannedDirectoryLinkAction::Replace {
                desired: self.directory("two", self.old_path()),
                previous,
            },
        };
        let temporary = matches!(action, Action::Replace).then(|| self.temporary_path());
        let mut record = RecordedAction::directory_link(&plan, temporary).unwrap();
        record.mark_running().unwrap();
        (plan, record)
    }

    fn execute(&self, action: Action, change: Option<(ClaimChange, usize)>) -> Result<(), String> {
        match self.effect {
            Effect::File => self.execute_file(action, change),
            Effect::Directory => {
                let (action, record) = self.directory_action(action);
                let store = resolve_store_root(self.path("store").as_path()).unwrap();
                let source_name = match action {
                    PlannedDirectoryLinkAction::Create { .. } => Some("one"),
                    PlannedDirectoryLinkAction::Remove { .. } => None,
                    _ => Some("two"),
                };
                let source = source_name.map(|name| {
                    verify_directory_source_for_execution(
                        &store,
                        &SourceRelativePath::parse(name).unwrap(),
                    )
                    .unwrap()
                });
                let executor = DirectoryLinkExecutor::new(self.path("home").as_path())
                    .unwrap()
                    .with_mutation_guard(self.guard(&record));
                executor.preflight(&action, source.as_ref()).unwrap();
                let _hook = change.map(|(claim, skipped)| self.rebind(claim, skipped));
                executor
                    .execute(&action, &record, source.as_ref())
                    .map_err(|error| error.to_string())
            }
        }
    }

    fn rebind(&self, claim: ClaimChange, skipped: usize) -> ExecutionHookGuard {
        let original = self.path(claim.rebound_path());
        let moved = self.path("moved");
        on_execution_boundary_after(BeforeMutationGuardCheck, skipped, move || {
            fs::rename(original.as_path(), moved.as_path())?;
            fs::write(original.as_path(), b"external replacement")
        })
    }

    fn restore(&self, claim: ClaimChange) {
        let original = self.path(claim.rebound_path());
        assert_eq!(
            fs::read(original.as_path()).unwrap(),
            b"external replacement"
        );
        fs::remove_file(original.as_path()).unwrap();
        fs::rename(self.path("moved").as_path(), original.as_path()).unwrap();
    }

    fn assert_link(&self, target: &ResolvedPath, name: &str) {
        let observed =
            ResolvedPath::from_platform_canonicalized(fs::read_link(target.as_path()).unwrap())
                .unwrap();
        assert_eq!(observed, self.source_path(name));
    }

    fn assert_sources_intact(&self) {
        for (name, bytes) in [("one", "old source"), ("two", "new source")] {
            let source = self.source_path(name);
            let payload = match self.effect {
                Effect::File => source.as_path().to_owned(),
                Effect::Directory => source.as_path().join("payload"),
            };
            assert_eq!(fs::read_to_string(payload).unwrap(), bytes);
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(self.root.as_path());
    }
}

#[derive(Clone, Copy)]
enum ClaimChange {
    Competing,
    Protected,
    #[cfg(unix)]
    ActiveParent,
}

impl ClaimChange {
    fn rebound_path(self) -> &'static str {
        match self {
            Self::Competing => "home/other",
            Self::Protected => "protected",
            #[cfg(unix)]
            Self::ActiveParent => "home/active",
        }
    }
}

fn assert_missing(path: &ResolvedPath) {
    assert_eq!(
        fs::symlink_metadata(path.as_path()).unwrap_err().kind(),
        io::ErrorKind::NotFound,
    );
}

fn assert_guard_rejection(error: &str, path: &Path) {
    let expected = format!("Directory Copy disjointness check for {}", path.display());
    assert!(
        error.contains(&expected),
        "expected {expected:?} in {error}"
    );
}

#[test]
fn link_create_and_remove_recheck_the_competing_tree_before_mutation() {
    for effect in EFFECTS {
        let fixture = Fixture::new(effect);
        let target = fixture.old_path();
        let change = ClaimChange::Competing;
        let error = fixture
            .execute(Action::Create, Some((change, 0)))
            .unwrap_err();
        assert_guard_rejection(&error, target.as_path());
        assert_missing(&target);
        fixture.restore(change);
        fixture.execute(Action::Create, None).unwrap();
        fixture.assert_link(&target, "one");

        let error = fixture
            .execute(Action::Remove, Some((change, 0)))
            .unwrap_err();
        assert_guard_rejection(&error, target.as_path());
        fixture.assert_link(&target, "one");
        fixture.restore(change);
        fixture.execute(Action::Remove, None).unwrap();
        assert_missing(&target);
        fixture.assert_sources_intact();
    }
}

#[cfg(windows)]
#[test]
fn link_creation_rechecks_the_competing_tree_before_setting_the_reparse_point() {
    for effect in EFFECTS {
        let fixture = Fixture::new(effect);
        let target = fixture.old_path();
        let change = ClaimChange::Competing;
        let error = fixture
            .execute(Action::Create, Some((change, 1)))
            .unwrap_err();
        assert_guard_rejection(&error, target.as_path());
        let placeholder = fs::symlink_metadata(target.as_path()).unwrap();
        assert!(!placeholder.file_type().is_symlink());
        match effect {
            Effect::File => {
                assert!(placeholder.is_file());
                assert_eq!(placeholder.len(), 0);
            }
            Effect::Directory => {
                assert!(placeholder.is_dir());
                assert_eq!(fs::read_dir(target.as_path()).unwrap().count(), 0);
            }
        }
        fixture.restore(change);
        fs::rename(target.as_path(), fixture.path("held-placeholder").as_path()).unwrap();
        fixture.execute(Action::Create, None).unwrap();
        fixture.assert_link(&target, "one");
        fixture.assert_sources_intact();
    }
}

#[test]
fn link_relocation_rechecks_competing_tree_at_publication_and_at_old_target_removal() {
    // Windows checks both the new entry's name creation and its reparse-point installation.
    let creation_checks = 1 + usize::from(cfg!(windows));
    for effect in EFFECTS {
        for (skipped, new_link_exists) in [(0, false), (creation_checks, true)] {
            let fixture = Fixture::new(effect);
            let old = fixture.old_path();
            let new = fixture.new_path();
            let change = ClaimChange::Competing;
            fixture.execute(Action::Create, None).unwrap();
            let error = fixture
                .execute(Action::Relocate, Some((change, skipped)))
                .unwrap_err();

            if matches!(effect, Effect::Directory) {
                let blocked = if new_link_exists { &old } else { &new };
                assert_guard_rejection(&error, blocked.as_path());
            } else {
                // File Link relocation reports the exact old and new observations after a rejection.
                assert!(error.contains("relocation aftermath is"), "{error}");
            }
            fixture.assert_link(&old, "one");
            if new_link_exists {
                fixture.assert_link(&new, "two");
                fs::rename(
                    new.as_path(),
                    fixture.path("home/active/displaced").as_path(),
                )
                .unwrap();
            } else {
                assert_missing(&new);
            }
            fixture.restore(change);
            fixture.execute(Action::Relocate, None).unwrap();
            assert_missing(&old);
            fixture.assert_link(&new, "two");
            fixture.assert_sources_intact();
        }
    }
}

#[test]
fn link_replacement_rechecks_staging_both_rename_operands_and_recovery_cleanup() {
    let staging_checks = 1 + usize::from(cfg!(windows));
    for effect in EFFECTS {
        for (change, skipped) in [
            (ClaimChange::Protected, 0),
            (ClaimChange::Protected, staging_checks),
            (ClaimChange::Competing, staging_checks + 1),
        ] {
            let fixture = Fixture::new(effect);
            let target = fixture.old_path();
            let temporary = fixture.temporary_path();
            fixture.execute(Action::Create, None).unwrap();
            let error = fixture
                .execute(Action::Replace, Some((change, skipped)))
                .unwrap_err();
            let blocked = if skipped > staging_checks {
                &target
            } else {
                &temporary
            };
            assert_guard_rejection(&error, blocked.as_path());
            fixture.assert_link(&target, "one");
            if skipped == 0 {
                assert_missing(&temporary);
                fixture.restore(change);
            } else {
                fixture.assert_link(&temporary, "two");
                fixture.restore(change);
                let record = match effect {
                    Effect::File => fixture.file_action(Action::Replace).1,
                    Effect::Directory => fixture.directory_action(Action::Replace).1,
                };
                let executor = FileLinkExecutor::new(fixture.path("home").as_path())
                    .unwrap()
                    .with_mutation_guard(fixture.guard(&record));
                let cleanup = || match effect {
                    Effect::File => executor.cleanup_recorded_replacement_temporary(&record),
                    Effect::Directory => {
                        executor.cleanup_recorded_directory_link_temporary(&record)
                    }
                };
                let hook = fixture.rebind(change, 0);
                assert_guard_rejection(&cleanup().unwrap_err().to_string(), temporary.as_path());
                fixture.assert_link(&target, "one");
                fixture.assert_link(&temporary, "two");
                drop(hook);
                fixture.restore(change);
                cleanup().unwrap();
                assert_missing(&temporary);
                fixture.assert_link(&target, "one");
            }
            fixture.execute(Action::Replace, None).unwrap();
            fixture.assert_link(&target, "two");
            assert_missing(&temporary);
            fixture.assert_sources_intact();
        }
    }
}

#[cfg(unix)]
#[test]
fn link_replacement_rejects_a_rebound_target_and_temporary_parent() {
    for effect in EFFECTS {
        let fixture = Fixture::new(effect);
        let change = ClaimChange::ActiveParent;
        let temporary = fixture.temporary_path();
        fixture.execute(Action::Create, None).unwrap();

        let error = fixture
            .execute(Action::Replace, Some((change, 1)))
            .unwrap_err();
        assert_guard_rejection(&error, temporary.as_path());
        fixture.assert_link(&fixture.path("moved/first"), "one");
        fixture.assert_link(&fixture.path("moved/staged"), "two");

        fixture.restore(change);
        let record = match effect {
            Effect::File => fixture.file_action(Action::Replace).1,
            Effect::Directory => fixture.directory_action(Action::Replace).1,
        };
        let executor = FileLinkExecutor::new(fixture.path("home").as_path())
            .unwrap()
            .with_mutation_guard(fixture.guard(&record));
        match effect {
            Effect::File => executor
                .cleanup_recorded_replacement_temporary(&record)
                .unwrap(),
            Effect::Directory => executor
                .cleanup_recorded_directory_link_temporary(&record)
                .unwrap(),
        }
        fixture.execute(Action::Replace, None).unwrap();
        fixture.assert_link(&fixture.old_path(), "two");
        assert_missing(&temporary);
        fixture.assert_sources_intact();
    }
}
