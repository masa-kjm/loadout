//! Executes recorded Directory Copy filesystem steps using retained, rechecked handles.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::domain::directory_copy::{TreeEntryKind, TreeFingerprint};
use crate::domain::file_copy::ContentFingerprint;
use crate::domain::paths::ResolvedPath;
use crate::filesystem::EntryIdentity;
use crate::filesystem::tree::{EntryError, TreeHandle, UnsafeTreeEntry};
use crate::inspection::directory_copy::{
    CompleteTree, ObservedEntry, TreeObservation, TreePath, at, observe_source, observe_target,
    read_file, require_same, sorted_names,
};
use crate::inspection::path_claims::ClaimIssue;
use crate::inspection::source::PhysicalStoreRoot;

#[derive(Debug)]
pub(crate) enum TreeExecutionError {
    Observation(TreeObservation),
    Claim(ClaimIssue),
    Proof {
        path: PathBuf,
        requirement: &'static str,
    },
    Filesystem {
        path: PathBuf,
        source: io::Error,
    },
    Durability {
        path: PathBuf,
        source: io::Error,
    },
    StagedAssociation {
        path: PathBuf,
        source: Box<Self>,
    },
    StagedSubstituted {
        path: PathBuf,
    },
    PublicationUnverified {
        path: PathBuf,
        source: Box<Self>,
    },
}

impl fmt::Display for TreeExecutionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Observation(observation) => observation.fmt(formatter),
            Self::Claim(issue) => write!(
                formatter,
                "cannot prove {} disjoint from {} ({:?})",
                issue.file.path.as_path().display(),
                issue.other.display(),
                issue.kind,
            ),
            Self::Proof { path, requirement } => {
                write!(formatter, "{}: {}", path.display(), requirement)
            }
            Self::Filesystem { path, source } => {
                write!(formatter, "{}: {}", path.display(), source)
            }
            Self::Durability { path, source } => write!(
                formatter,
                "cannot make {} durable: {}",
                path.display(),
                source
            ),
            Self::StagedAssociation { path, source } => write!(
                formatter,
                "cannot prove the original staged root still names {}: {}",
                path.display(),
                source,
            ),
            Self::StagedSubstituted { path } => write!(
                formatter,
                "observed a different entry at the recorded staged root {}",
                path.display(),
            ),
            Self::PublicationUnverified { path, source } => write!(
                formatter,
                "cannot verify publication at {}: {}",
                path.display(),
                source,
            ),
        }
    }
}

impl std::error::Error for TreeExecutionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Observation(error) => Some(error),
            Self::Filesystem { source, .. } | Self::Durability { source, .. } => Some(source),
            Self::StagedAssociation { source, .. } | Self::PublicationUnverified { source, .. } => {
                Some(source)
            }
            Self::Claim(_) | Self::Proof { .. } | Self::StagedSubstituted { .. } => None,
        }
    }
}

impl From<TreeObservation> for TreeExecutionError {
    fn from(observation: TreeObservation) -> Self {
        Self::Observation(observation)
    }
}

impl From<ClaimIssue> for TreeExecutionError {
    fn from(issue: ClaimIssue) -> Self {
        Self::Claim(issue)
    }
}

#[derive(Clone, Copy)]
pub(crate) enum TreeCapability {
    Forget,
    StageAndPublish,
    Remove,
}

pub(crate) struct TreeExecutor<'a> {
    declared_home: &'a ResolvedPath,
    canonical_home: &'a ResolvedPath,
}

impl<'a> TreeExecutor<'a> {
    pub(crate) fn new(declared_home: &'a ResolvedPath, canonical_home: &'a ResolvedPath) -> Self {
        Self {
            declared_home,
            canonical_home,
        }
    }

    pub(crate) fn observe(&self, path: &ResolvedPath) -> TreeObservation {
        observe_target(self.declared_home, self.canonical_home, path)
    }

    pub(crate) fn require_capabilities(
        &self,
        path: &ResolvedPath,
        capability: TreeCapability,
    ) -> Result<(), TreeExecutionError> {
        let location = self.location(path)?;
        match capability {
            TreeCapability::Forget => require_absence(&location, &location.recheck_parent()?, path),
            TreeCapability::StageAndPublish => location
                .recheck_writable_parent()?
                .require_publication_capability()
                .map_err(|error| at(path.as_path(), error).into()),
            TreeCapability::Remove => location
                .recheck_writable_parent()?
                .require_mutation_capability(true)
                .map_err(|error| at(path.as_path(), error).into()),
        }
    }

    pub(crate) fn require_removal_inventory(
        &self,
        path: &ResolvedPath,
        tree: &CompleteTree,
    ) -> Result<(), TreeExecutionError> {
        for observed in tree.removal_inventory.entries() {
            let entry_path = descendant(path, &observed.entry.path)?;
            let location = self.location(&entry_path)?;
            let parent = location.recheck_writable_parent()?;
            let entry = present(&location, &parent, &entry_path)?;
            require_inventory_entry(observed, &entry, &entry_path)?;
            parent
                .require_mutation_capability(true)
                .map_err(|error| at(entry_path.as_path(), error))?;
            parent
                .prepare_removal(location.name(), entry)
                .map_err(|error| at(entry_path.as_path(), error))?;
        }
        Ok(())
    }

    pub(crate) fn require_missing(&self, path: &ResolvedPath) -> Result<(), TreeExecutionError> {
        let location = self.location(path)?;
        require_absence(&location, &location.recheck_parent()?, path)
    }

    pub(crate) fn require_present(&self, path: &ResolvedPath) -> Result<(), TreeExecutionError> {
        let location = self.location(path)?;
        let current = present(&location, location.parent(), path)?;
        same_at(&location, path, &current)
    }

    pub(crate) fn require_tree(
        &self,
        path: &ResolvedPath,
        fingerprint: &TreeFingerprint,
    ) -> Result<CompleteTree, TreeExecutionError> {
        complete(self.observe(path), path, fingerprint)
    }

    pub(crate) fn require_source(
        &self,
        store: &PhysicalStoreRoot,
        path: &ResolvedPath,
        fingerprint: &TreeFingerprint,
    ) -> Result<CompleteTree, TreeExecutionError> {
        complete(observe_source(store, path), path, fingerprint)
    }

    pub(crate) fn stage(
        &self,
        store: &PhysicalStoreRoot,
        source: &ResolvedPath,
        temporary: &ResolvedPath,
        fingerprint: &TreeFingerprint,
        mut guard: impl FnMut() -> Result<(), TreeExecutionError>,
    ) -> Result<CompleteTree, TreeExecutionError> {
        self.require_capabilities(temporary, TreeCapability::StageAndPublish)?;
        let source_tree = self.require_source(store, source, fingerprint)?;
        let source_root = TreePath::open(store.declared_path(), store.as_path(), source)?;
        let temporary_root = self.location(temporary)?;
        #[cfg(test)]
        crate::test_support::execution_boundary(
            crate::test_support::ExecutionBoundary::BeforeTreeStagingRecheck,
        )
        .map_err(|source| filesystem(temporary.as_path(), source))?;
        guard()?;
        let parent = temporary_root.recheck_writable_parent()?;
        require_absence(&temporary_root, &parent, temporary)?;
        #[cfg(test)]
        crate::test_support::execution_boundary(
            crate::test_support::ExecutionBoundary::BeforeTemporaryCreation,
        )
        .map_err(|source| filesystem(temporary.as_path(), source))?;
        let root = parent
            .create_directory(temporary_root.name())
            .map_err(|error| at(temporary.as_path(), error))?;
        #[cfg(test)]
        crate::test_support::execution_boundary(
            crate::test_support::ExecutionBoundary::AfterTemporaryCreation,
        )
        .map_err(|source| filesystem(temporary.as_path(), source))?;
        guard()?;
        same_at(&temporary_root, temporary, &root)?;
        root.set_staged_permissions()
            .map_err(|source| filesystem(temporary.as_path(), source))?;
        let directories = Self::stage_entries(
            source,
            &source_root,
            &source_tree,
            temporary,
            &temporary_root,
            &root,
            &mut guard,
        )?;
        for (path, identity) in directories.into_iter().rev() {
            let location = temporary_root.descendant(&path)?;
            same_at(&temporary_root, temporary, &root)?;
            let entry = present(&location, &location.recheck_parent()?, &path)?;
            if entry.identity != identity || !entry.directory {
                return Err(proof(
                    &path,
                    "staged directory association changed before sync",
                ));
            }
            let writable = location.recheck_writable_directory(&entry)?;
            sync(&writable, path.as_path())?;
            same_at(&location, &path, &writable)?;
        }
        let current_parent = temporary_root.recheck_writable_parent()?;
        require_same(&parent, &current_parent, parent_path(temporary))?;
        same_at(&temporary_root, temporary, &root)?;
        sync(&current_parent, parent_path(temporary))?;
        temporary_root.recheck_parent()?;
        self.verify_staged_handle(temporary, fingerprint, &root)
    }

    fn stage_entries(
        source: &ResolvedPath,
        source_root: &TreePath<'_>,
        source_tree: &CompleteTree,
        temporary: &ResolvedPath,
        temporary_root: &TreePath<'_>,
        root: &TreeHandle,
        guard: &mut impl FnMut() -> Result<(), TreeExecutionError>,
    ) -> Result<Vec<(ResolvedPath, EntryIdentity)>, TreeExecutionError> {
        let mut directories = vec![(temporary.clone(), root.identity.clone())];
        let mut staged = BTreeMap::from([(Vec::new(), root.identity.clone())]);
        for observed in source_tree.removal_inventory.entries().iter().skip(1) {
            let relative = &observed.entry.path;
            let path = descendant(temporary, relative)?;
            let location = temporary_root.descendant(&path)?;
            let read = match observed.entry.kind {
                TreeEntryKind::Directory => None,
                TreeEntryKind::File(_) => {
                    let source_file = descendant(source, relative)?;
                    Some(source_file)
                }
            };
            guard()?;
            same_at(temporary_root, temporary, root)?;
            let parent = location.recheck_writable_parent()?;
            check_staged_parents(&location, &staged, relative, &path)?;
            require_absence(&location, &parent, &path)?;
            if let Some(source_file) = read {
                let mut destination = parent
                    .create_file(location.name())
                    .map_err(|error| at(path.as_path(), error))?;
                guard()?;
                same_at(temporary_root, temporary, root)?;
                same_at(&location, &path, &destination)?;
                destination
                    .set_staged_permissions()
                    .map_err(|source| filesystem(path.as_path(), source))?;

                let source_location = source_root.descendant(&source_file)?;
                same_at(source_root, source, &source_tree.root)?;
                let mut input = present(
                    &source_location,
                    &source_location.recheck_parent()?,
                    &source_file,
                )?;
                require_inventory_entry(observed, &input, &source_file)?;
                guard()?;
                same_at(&source_location, &source_file, &input)?;
                same_at(&location, &path, &destination)?;
                copy_file(&mut input, &mut destination, observed, &source_file, &path)?;
                same_at(&source_location, &source_file, &input)?;
                same_at(source_root, source, &source_tree.root)?;
                #[cfg(test)]
                crate::test_support::execution_boundary(
                    crate::test_support::ExecutionBoundary::BeforeFileSync,
                )
                .map_err(|source| durability(path.as_path(), source))?;
                destination
                    .sync_file()
                    .map_err(|source| durability(path.as_path(), source))?;
                same_at(&location, &path, &destination)?;
            } else {
                let directory = parent
                    .create_directory(location.name())
                    .map_err(|error| at(path.as_path(), error))?;
                guard()?;
                same_at(temporary_root, temporary, root)?;
                same_at(&location, &path, &directory)?;
                directory
                    .set_staged_permissions()
                    .map_err(|source| filesystem(path.as_path(), source))?;
                staged.insert(relative.clone(), directory.identity.clone());
                directories.push((path, directory.identity));
            }
        }
        Ok(directories)
    }

    pub(crate) fn verify_staged(
        &self,
        temporary: &ResolvedPath,
        fingerprint: &TreeFingerprint,
        staged: &CompleteTree,
    ) -> Result<CompleteTree, TreeExecutionError> {
        self.verify_staged_handle(temporary, fingerprint, &staged.root)
    }

    pub(crate) fn check_staged_association(
        &self,
        temporary: &ResolvedPath,
        staged: &CompleteTree,
    ) -> Result<(), TreeExecutionError> {
        self.check_staged_root(temporary, &staged.root)
    }

    fn check_staged_root(
        &self,
        temporary: &ResolvedPath,
        root: &TreeHandle,
    ) -> Result<(), TreeExecutionError> {
        let location = self
            .location(temporary)
            .map_err(|error| staged_association(temporary, error))?;
        let parent = location
            .recheck_parent()
            .map_err(|error| staged_association(temporary, error.into()))?;
        staged_entry(&location, &parent, temporary, root).map(|_| ())
    }

    fn verify_staged_handle(
        &self,
        temporary: &ResolvedPath,
        fingerprint: &TreeFingerprint,
        root: &TreeHandle,
    ) -> Result<CompleteTree, TreeExecutionError> {
        self.check_staged_root(temporary, root)?;
        let observation = self.observe(temporary);
        if staged_root_is_different(temporary, &observation) {
            return Err(staged_substituted(temporary));
        }
        if matches!(observation, TreeObservation::Missing)
            || matches!(&observation,
                TreeObservation::Unsafe { path, .. } | TreeObservation::Unavailable { path, .. }
                if temporary.as_path().starts_with(path))
        {
            return Err(staged_association(temporary, observation.into()));
        }
        self.check_staged_root(temporary, root)?;
        if let TreeObservation::Complete(tree) = &observation {
            require_same(root, &tree.root, temporary.as_path())
                .map_err(|_| staged_substituted(temporary))?;
        }
        complete(observation, temporary, fingerprint)
    }

    pub(crate) fn remove(
        &self,
        path: &ResolvedPath,
        complete: CompleteTree,
        guarded_temporary: bool,
        mut guard: impl FnMut(bool) -> Result<(), TreeExecutionError>,
    ) -> Result<(), TreeExecutionError> {
        let root_location = self.location(path).map_err(|error| {
            if guarded_temporary {
                staged_association(path, error)
            } else {
                error
            }
        })?;
        let mut root = Some(complete.root);
        let inventory = complete.removal_inventory.entries();
        let mut entries = inventory.iter().collect::<Vec<_>>();
        entries.sort_by(|left, right| {
            right
                .entry
                .path
                .len()
                .cmp(&left.entry.path.len())
                .then_with(|| left.entry.path.cmp(&right.entry.path))
        });
        let mut membership = Membership::from_entries(inventory);
        for (index, observed) in entries.into_iter().enumerate() {
            let check_root = |root: &TreeHandle| {
                if guarded_temporary {
                    self.check_staged_root(path, root)
                } else {
                    same_at(&root_location, path, root)
                }
            };
            check_root(root.as_deref().expect("root remains until its deletion"))?;
            let relative = &observed.entry.path;
            let entry_path = descendant(path, relative)?;
            let location = self.location(&entry_path)?;
            let parent = location.recheck_writable_parent()?;
            parent
                .require_mutation_capability(true)
                .map_err(|error| at(entry_path.as_path(), error))?;
            let entry = present(&location, &parent, &entry_path)?;
            require_inventory_entry(observed, &entry, &entry_path)?;
            let mut entry = parent
                .prepare_removal(location.name(), entry)
                .map_err(|error| {
                    if guarded_temporary && relative.is_empty() {
                        staged_removal_error(path, error)
                    } else {
                        at(entry_path.as_path(), error).into()
                    }
                })?;
            if index == 0 {
                let first_guard = match guard(true) {
                    Err(
                        error @ (TreeExecutionError::StagedAssociation { .. }
                        | TreeExecutionError::StagedSubstituted { .. }),
                    ) => return Err(error),
                    result => result,
                };
                check_root(root.as_deref().expect("root remains until its deletion"))?;
                first_guard?;
            }
            #[cfg(test)]
            crate::test_support::execution_boundary(
                crate::test_support::ExecutionBoundary::BeforeTreeRemovalRecheck,
            )
            .map_err(|source| filesystem(entry_path.as_path(), source))?;
            let immediate_guard = guard(false);
            check_root(root.as_deref().expect("root remains until its deletion"))?;
            immediate_guard?;
            let parent = location.recheck_writable_parent()?;
            membership.check(path, relative, &location, &entry, &entry_path)?;
            if let TreeEntryKind::File(expected) = &observed.entry.kind {
                let actual = read_file(
                    &mut entry,
                    &parent,
                    location.name(),
                    relative.clone(),
                    entry_path.as_path(),
                    &mut |_| {},
                )?;
                if actual.entry.kind != TreeEntryKind::File(expected.clone()) {
                    return Err(proof(&entry_path, "inventoried file contents changed"));
                }
            }
            let current_parent = location.recheck_parent()?;
            if relative.is_empty() && guarded_temporary {
                staged_entry(&location, &current_parent, path, &entry)?;
            } else {
                same_entry(&location, &current_parent, &entry_path, &entry)?;
            }
            if relative.is_empty() {
                // NTFS finalizes disposition only after all of the entry's handles close.
                drop(root.take());
            }
            let result = Self::finish_delete(&location, &parent, &entry_path, entry);
            if result.is_err()
                && guarded_temporary
                && let Some(root) = root.as_deref()
            {
                check_root(root)?;
            }
            result?;
            membership.removed(relative);
        }
        let parent = root_location.recheck_parent()?;
        require_absence(&root_location, &parent, path)
    }

    fn finish_delete(
        location: &TreePath<'_>,
        parent: &TreeHandle,
        path: &ResolvedPath,
        entry: TreeHandle,
    ) -> Result<(), TreeExecutionError> {
        parent
            .remove_child(location.name(), entry)
            .map_err(|source| filesystem(path.as_path(), source))?;
        location
            .recheck_parent()
            .map_err(|error| durability(parent_path(path), io::Error::other(error)))?;
        sync(parent, parent_path(path))?;
        let parent = location
            .recheck_parent()
            .map_err(|error| durability(parent_path(path), io::Error::other(error)))?;
        require_absence(location, &parent, path)
    }

    pub(crate) fn publish(
        &self,
        temporary: &ResolvedPath,
        target: &ResolvedPath,
        fingerprint: &TreeFingerprint,
        staged: &CompleteTree,
        mut guard: impl FnMut(bool) -> Result<(), TreeExecutionError>,
    ) -> Result<(), TreeExecutionError> {
        if parent_path(temporary) != parent_path(target) || temporary == target {
            return Err(proof(
                temporary,
                "publication requires a distinct sibling path",
            ));
        }
        guard(true)?;
        let from = self.location(temporary)?;
        let to = self.location(target)?;
        let source_parent = from.recheck_parent()?;
        let parent = to.recheck_writable_parent()?;
        require_same(&source_parent, &parent, parent_path(target))?;
        parent
            .require_publication_capability()
            .map_err(|error| at(target.as_path(), error))?;
        require_absence(&to, &parent, target)?;
        let current = staged_entry(&from, &parent, temporary, &staged.root)?;
        let entry = parent
            .prepare_removal(from.name(), current)
            .map_err(|error| staged_removal_error(temporary, error))?;
        #[cfg(test)]
        crate::test_support::execution_boundary(
            crate::test_support::ExecutionBoundary::BeforeTreePublicationRecheck,
        )
        .map_err(|source| filesystem(target.as_path(), source))?;
        guard(false)?;
        let verified = self.verify_staged(temporary, fingerprint, staged)?;
        let parent = to.recheck_writable_parent()?;
        staged_entry(&from, &parent, temporary, &entry)?;
        require_absence(&to, &parent, target)?;
        #[cfg(test)]
        crate::test_support::execution_boundary(
            crate::test_support::ExecutionBoundary::AfterFinalRecheck,
        )
        .map_err(|source| filesystem(target.as_path(), source))?;
        parent
            .publish_child(from.name(), entry, to.name())
            .map_err(|source| filesystem(target.as_path(), source))?;
        to.recheck_parent()
            .map_err(|error| durability(parent_path(target), io::Error::other(error)))?;
        sync(&parent, parent_path(target))?;
        let postcondition = || {
            let final_tree = self.require_tree(target, fingerprint)?;
            require_same(&verified.root, &final_tree.root, target.as_path())?;
            require_absence(&from, &from.recheck_parent()?, temporary)?;
            same_at(&to, target, &final_tree.root)
        };
        postcondition().map_err(|source| TreeExecutionError::PublicationUnverified {
            path: target.as_path().to_owned(),
            source: Box::new(source),
        })
    }

    pub(crate) fn sync_missing(&self, path: &ResolvedPath) -> Result<(), TreeExecutionError> {
        let location = self.location(path)?;
        let parent = location
            .recheck_writable_parent()
            .map_err(|error| durability(parent_path(path), io::Error::other(error)))?;
        require_absence(&location, &parent, path)?;
        parent.require_mutation_capability(false).map_err(|error| {
            durability(
                parent_path(path),
                io::Error::other(at(path.as_path(), error)),
            )
        })?;
        sync(&parent, parent_path(path))?;
        #[cfg(all(test, windows))]
        if let Some(hook) = crate::test_support::take_execution_hook(
            crate::test_support::ExecutionBoundary::AfterRecoverySync,
        ) {
            return Ok(location.recheck_missing_after_test_hook(parent, hook)?);
        }
        #[cfg(all(test, target_os = "linux"))]
        crate::test_support::execution_boundary(
            crate::test_support::ExecutionBoundary::AfterRecoverySync,
        )
        .map_err(|source| durability(parent_path(path), source))?;
        require_absence(&location, &location.recheck_parent()?, path)
    }

    fn location<'b>(&'b self, path: &'b ResolvedPath) -> Result<TreePath<'b>, TreeExecutionError> {
        Ok(TreePath::open(
            self.declared_home.as_path(),
            self.canonical_home,
            path,
        )?)
    }
}

fn check_staged_parents(
    location: &TreePath<'_>,
    staged: &BTreeMap<Vec<String>, EntryIdentity>,
    relative: &[String],
    path: &ResolvedPath,
) -> Result<(), TreeExecutionError> {
    for (depth, directory) in location.tree_parents(relative.len()).iter().enumerate() {
        if staged.get(&relative[..depth]) != Some(&directory.identity) {
            return Err(proof(path, "staged parent association changed"));
        }
    }
    Ok(())
}

fn copy_file(
    input: &mut TreeHandle,
    destination: &mut TreeHandle,
    observed: &ObservedEntry,
    source_path: &ResolvedPath,
    target_path: &ResolvedPath,
) -> Result<(), TreeExecutionError> {
    let mut digest = Sha256::new();
    let mut buffer = [0u8; 32 * 1024];
    loop {
        let count = input
            .file
            .read(&mut buffer)
            .map_err(|source| filesystem(source_path.as_path(), source))?;
        if count == 0 {
            break;
        }
        digest.update(&buffer[..count]);
        destination
            .file
            .write_all(&buffer[..count])
            .map_err(|source| filesystem(target_path.as_path(), source))?;
    }
    input
        .require_primary_payload()
        .map_err(|error| at(source_path.as_path(), error))?;
    let actual = ContentFingerprint::parse(format!("sha256:{:x}", digest.finalize()))
        .expect("generated digest has canonical spelling");
    if observed.entry.kind != TreeEntryKind::File(actual) {
        return Err(proof(
            source_path,
            "Source file differs from the planned fingerprint",
        ));
    }
    Ok(())
}

struct Membership<'a> {
    remaining: BTreeMap<&'a [String], BTreeSet<&'a OsStr>>,
    identities: BTreeMap<&'a [String], &'a EntryIdentity>,
}

impl<'a> Membership<'a> {
    fn from_entries(entries: &'a [ObservedEntry]) -> Self {
        let mut remaining = BTreeMap::<_, BTreeSet<_>>::new();
        let mut identities = BTreeMap::new();
        for observed in entries {
            let path = observed.entry.path.as_slice();
            if let Some((name, parent)) = path.split_last() {
                remaining
                    .entry(parent)
                    .or_default()
                    .insert(OsStr::new(name));
            }
            if matches!(observed.entry.kind, TreeEntryKind::Directory) {
                remaining.entry(path).or_default();
                identities.insert(path, &observed.identity);
            }
        }
        Self {
            remaining,
            identities,
        }
    }

    fn check(
        &self,
        root: &ResolvedPath,
        relative: &[String],
        location: &TreePath<'_>,
        entry: &TreeHandle,
        path: &ResolvedPath,
    ) -> Result<(), TreeExecutionError> {
        for (depth, directory) in location.tree_parents(relative.len()).iter().enumerate() {
            let prefix = &relative[..depth];
            let directory_path = descendant(root, prefix)?;
            if self.identities.get(prefix) != Some(&&directory.identity) {
                return Err(proof(
                    &directory_path,
                    "inventoried parent association changed",
                ));
            }
            self.check_directory(prefix, directory, &directory_path)?;
        }
        if entry.directory {
            self.check_directory(relative, entry, path)?;
            if !self.remaining[relative].is_empty() {
                return Err(proof(path, "inventoried directory is not empty"));
            }
        }
        Ok(())
    }

    fn check_directory(
        &self,
        relative: &[String],
        directory: &TreeHandle,
        path: &ResolvedPath,
    ) -> Result<(), TreeExecutionError> {
        directory
            .require_primary_payload()
            .map_err(|error| at(path.as_path(), error))?;
        let names = sorted_names(directory, path.as_path())?;
        if names
            .iter()
            .map(OsString::as_os_str)
            .ne(self.remaining[relative].iter().copied())
        {
            return Err(proof(
                path,
                "directory membership differs from the remaining removal inventory",
            ));
        }
        Ok(())
    }

    fn removed(&mut self, relative: &[String]) {
        if let Some((name, parent)) = relative.split_last() {
            self.remaining
                .get_mut(parent)
                .expect("a recorded entry has an inventoried parent")
                .remove(OsStr::new(name));
        }
    }
}

fn complete(
    observation: TreeObservation,
    path: &ResolvedPath,
    fingerprint: &TreeFingerprint,
) -> Result<CompleteTree, TreeExecutionError> {
    let TreeObservation::Complete(tree) = observation else {
        return Err(observation.into());
    };
    if tree.manifest.fingerprint() != fingerprint {
        return Err(proof(path, "whole-tree fingerprint changed"));
    }
    Ok(tree)
}

fn parent_path(path: &ResolvedPath) -> &Path {
    path.as_path()
        .parent()
        .expect("directory copy path has a parent")
}

fn descendant(
    root: &ResolvedPath,
    relative: &[String],
) -> Result<ResolvedPath, TreeExecutionError> {
    let path = root.as_path().join(relative.iter().collect::<PathBuf>());
    ResolvedPath::new(path).map_err(|error| filesystem(root.as_path(), io::Error::other(error)))
}

fn present(
    location: &TreePath<'_>,
    parent: &TreeHandle,
    path: &ResolvedPath,
) -> Result<TreeHandle, TreeExecutionError> {
    location
        .lookup(parent)?
        .ok_or_else(|| proof(path, "required entry is missing"))
}

fn require_absence(
    location: &TreePath<'_>,
    parent: &TreeHandle,
    path: &ResolvedPath,
) -> Result<(), TreeExecutionError> {
    if location.lookup(parent)?.is_some() {
        return Err(proof(path, "expected safe absence"));
    }
    Ok(())
}

fn same_at(
    location: &TreePath<'_>,
    path: &ResolvedPath,
    retained: &TreeHandle,
) -> Result<(), TreeExecutionError> {
    same_entry(location, &location.recheck_parent()?, path, retained)
}

fn same_entry(
    location: &TreePath<'_>,
    parent: &TreeHandle,
    path: &ResolvedPath,
    retained: &TreeHandle,
) -> Result<(), TreeExecutionError> {
    Ok(require_same(
        retained,
        &present(location, parent, path)?,
        path.as_path(),
    )?)
}

fn require_inventory_entry(
    observed: &ObservedEntry,
    current: &TreeHandle,
    path: &ResolvedPath,
) -> Result<(), TreeExecutionError> {
    if current.identity != observed.identity
        || current.directory != matches!(observed.entry.kind, TreeEntryKind::Directory)
    {
        return Err(proof(path, "inventoried entry identity or kind changed"));
    }
    current
        .require_primary_payload()
        .map_err(|error| at(path.as_path(), error))?;
    Ok(())
}

fn sync(directory: &TreeHandle, path: &Path) -> Result<(), TreeExecutionError> {
    #[cfg(test)]
    crate::test_support::execution_boundary(
        crate::test_support::ExecutionBoundary::BeforeDirectorySync,
    )
    .map_err(|source| durability(path, source))?;
    directory
        .sync_directory()
        .map_err(|source| durability(path, source))
}

fn proof(path: &ResolvedPath, requirement: &'static str) -> TreeExecutionError {
    TreeExecutionError::Proof {
        path: path.as_path().to_owned(),
        requirement,
    }
}

fn filesystem(path: &Path, source: io::Error) -> TreeExecutionError {
    TreeExecutionError::Filesystem {
        path: path.to_owned(),
        source,
    }
}

fn durability(path: &Path, source: io::Error) -> TreeExecutionError {
    TreeExecutionError::Durability {
        path: path.to_owned(),
        source,
    }
}

fn staged_association(path: &ResolvedPath, source: TreeExecutionError) -> TreeExecutionError {
    TreeExecutionError::StagedAssociation {
        path: path.as_path().to_owned(),
        source: Box::new(source),
    }
}

fn staged_substituted(path: &ResolvedPath) -> TreeExecutionError {
    TreeExecutionError::StagedSubstituted {
        path: path.as_path().to_owned(),
    }
}

fn staged_removal_error(path: &ResolvedPath, error: EntryError) -> TreeExecutionError {
    if matches!(error, EntryError::ChangedIdentity) {
        staged_substituted(path)
    } else {
        let observation = at(path.as_path(), error);
        if staged_root_is_different(path, &observation) {
            return staged_substituted(path);
        }
        observation.into()
    }
}

fn staged_root_is_different(path: &ResolvedPath, observation: &TreeObservation) -> bool {
    match observation {
        TreeObservation::NonDirectory => true,
        TreeObservation::Unsafe {
            path: entry,
            reason:
                UnsafeTreeEntry::LinkOrReparsePoint
                | UnsafeTreeEntry::SpecialEntry
                | UnsafeTreeEntry::MultipleLinks,
        } => entry == path.as_path(),
        _ => false,
    }
}

fn staged_entry(
    location: &TreePath<'_>,
    parent: &TreeHandle,
    path: &ResolvedPath,
    original: &TreeHandle,
) -> Result<TreeHandle, TreeExecutionError> {
    let current = match location.lookup(parent) {
        Ok(Some(current)) => current,
        Ok(None) => return Err(staged_association(path, TreeObservation::Missing.into())),
        Err(observation) if staged_root_is_different(path, &observation) => {
            return Err(staged_substituted(path));
        }
        Err(observation) => return Err(staged_association(path, observation.into())),
    };
    require_same(original, &current, path.as_path()).map_err(|_| staged_substituted(path))?;
    Ok(current)
}

#[cfg(all(test, any(target_os = "linux", windows)))]
mod tests;
