//! Complete tree observations shared by Directory Copy Source, Target, and staging.

use std::ffi::{OsStr, OsString};
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::domain::actual::ParentSafety;
use crate::domain::directory_copy::{TreeEntry, TreeEntryKind, TreeManifest};
use crate::domain::file_copy::ContentFingerprint;
use crate::domain::paths::{ResolvedPath, is_native_tree_component};
use crate::filesystem::EntryIdentity;
use crate::filesystem::tree::{EntryError, TreeHandle, UnsafeTreeEntry};
use crate::inspection::source::PhysicalStoreRoot;

#[derive(Debug)]
pub(crate) enum TreeObservation {
    Missing,
    NonDirectory,
    Complete(CompleteTree),
    Unsafe {
        path: PathBuf,
        reason: UnsafeTreeEntry,
    },
    Unavailable {
        path: PathBuf,
        source: io::Error,
    },
}

#[derive(Debug)]
pub(crate) struct CompleteTree {
    pub(crate) manifest: TreeManifest,
    pub(crate) removal_inventory: RemovalInventory,
    pub(crate) root: Box<TreeHandle>,
}

#[derive(Debug)]
pub(crate) struct RemovalInventory(Vec<ObservedEntry>);

impl RemovalInventory {
    pub(crate) fn entries(&self) -> &[ObservedEntry] {
        &self.0
    }
}

#[derive(Debug)]
pub(crate) struct ObservedEntry {
    pub(crate) identity: EntryIdentity,
    pub(crate) entry: TreeEntry,
}

impl fmt::Display for TreeObservation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing => formatter.write_str("directory tree is missing"),
            Self::NonDirectory => formatter.write_str("tree root is not a directory"),
            Self::Complete(_) => formatter.write_str("complete directory tree"),
            Self::Unsafe { path, reason } => write!(
                formatter,
                "unsafe tree entry {}: {reason:?}",
                path.display()
            ),
            Self::Unavailable { path, source } => write!(
                formatter,
                "directory tree unavailable at {}: {source}",
                path.display()
            ),
        }
    }
}

impl std::error::Error for TreeObservation {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Unavailable { source, .. } => Some(source),
            _ => None,
        }
    }
}

pub(crate) fn observe_source(
    store_root: &PhysicalStoreRoot,
    source: &ResolvedPath,
) -> TreeObservation {
    observe_source_tree(store_root, source, &mut |_| {})
}

fn observe_source_tree(
    store_root: &PhysicalStoreRoot,
    source: &ResolvedPath,
    visit: &mut impl FnMut(&Path),
) -> TreeObservation {
    #[cfg(test)]
    crate::test_support::assert_desired_dependencies_allowed();
    observe(
        store_root.declared_path(),
        store_root.as_path(),
        source,
        visit,
    )
}

pub(crate) fn observe_target(
    declared_home: &ResolvedPath,
    canonical_home: &ResolvedPath,
    target: &ResolvedPath,
) -> TreeObservation {
    #[cfg(test)]
    crate::test_support::assert_target_inspection_allowed();
    observe(declared_home.as_path(), canonical_home, target, &mut |_| {})
}

pub(crate) fn target_parent_safety(
    home: &ResolvedPath,
    target: &ResolvedPath,
    observation: &TreeObservation,
) -> Option<(PathBuf, ParentSafety)> {
    let target = target.as_path();
    if target == home.as_path() || !target.starts_with(home.as_path()) {
        return Some((target.to_owned(), ParentSafety::OutsideHome));
    }
    match observation {
        TreeObservation::Unsafe { path, reason } if path != target && target.starts_with(path) => {
            let safety = match reason {
                UnsafeTreeEntry::LinkOrReparsePoint if cfg!(windows) => ParentSafety::ReparsePoint,
                UnsafeTreeEntry::LinkOrReparsePoint => ParentSafety::Symlink,
                UnsafeTreeEntry::SpecialEntry => ParentSafety::NotDirectory,
                _ => return None,
            };
            Some((path.clone(), safety))
        }
        TreeObservation::Unavailable { path, source }
            if path != target
                && target.starts_with(path)
                && source.kind() == io::ErrorKind::NotFound =>
        {
            Some((path.clone(), ParentSafety::Missing))
        }
        _ => None,
    }
}

fn observe(
    declared_anchor: &Path,
    anchor: &ResolvedPath,
    tree: &ResolvedPath,
    visit: &mut impl FnMut(&Path),
) -> TreeObservation {
    match observe_tree(declared_anchor, anchor, tree, visit) {
        Ok(observation) | Err(observation) => observation,
    }
}

fn observe_tree(
    declared_anchor: &Path,
    anchor: &ResolvedPath,
    tree: &ResolvedPath,
    visit: &mut impl FnMut(&Path),
) -> Result<TreeObservation, TreeObservation> {
    let location = TreePath::open(declared_anchor, anchor, tree)?;
    let root = location.lookup(location.parent())?;
    let result = match root {
        None => TreeObservation::Missing,
        Some(ref entry) if !entry.directory => TreeObservation::NonDirectory,
        Some(entry) => {
            let complete = walk_tree(entry, tree.as_path(), visit)?;
            let current = required(
                location.lookup(&location.recheck_parent()?)?,
                tree.as_path(),
            )?;
            require_same(&complete.root, &current, tree.as_path())?;
            return Ok(TreeObservation::Complete(complete));
        }
    };
    let current = location.lookup(&location.recheck_parent()?)?;
    match (&root, current) {
        (None, None) => Ok(result),
        (Some(original), Some(current)) => {
            require_same(original, &current, tree.as_path())?;
            Ok(result)
        }
        _ => Err(changed(tree.as_path())),
    }
}

/// Retains the exact, no-follow parent chain used to address one tree entry.
pub(crate) struct TreePath<'a> {
    declared_anchor: &'a Path,
    anchor: &'a ResolvedPath,
    path: &'a ResolvedPath,
    ancestors: Vec<&'a OsStr>,
    name: &'a OsStr,
    parents: Vec<TreeHandle>,
}

impl<'a> TreePath<'a> {
    pub(crate) fn open(
        declared_anchor: &'a Path,
        anchor: &'a ResolvedPath,
        entry: &'a ResolvedPath,
    ) -> Result<Self, TreeObservation> {
        let relative = entry
            .as_path()
            .strip_prefix(anchor.as_path())
            .map_err(|_| {
                unavailable(
                    entry.as_path(),
                    io::Error::other("tree is outside its physical anchor"),
                )
            })?;
        let names = relative.iter().collect::<Vec<_>>();
        let Some((name, ancestors)) = names.split_last() else {
            return Err(unavailable(
                entry.as_path(),
                io::Error::other("tree equals its physical anchor"),
            ));
        };
        let mut parents = vec![open_anchor(declared_anchor, anchor)?];
        let mut path = anchor.as_path().to_path_buf();
        for component in ancestors {
            path.push(component);
            let entry = lookup(parents.last().expect("anchor retained"), component, &path)?
                .ok_or_else(|| {
                    unavailable(
                        &path,
                        io::Error::new(io::ErrorKind::NotFound, "required tree parent is missing"),
                    )
                })?;
            require_directory(&entry, &path)?;
            parents.push(entry);
        }

        Ok(Self {
            declared_anchor,
            anchor,
            path: entry,
            ancestors: ancestors.to_vec(),
            name,
            parents,
        })
    }

    pub(crate) fn name(&self) -> &OsStr {
        self.name
    }

    pub(crate) fn parent(&self) -> &TreeHandle {
        self.parents.last().expect("anchor retained")
    }

    pub(crate) fn tree_parents(&self, depth: usize) -> &[TreeHandle] {
        &self.parents[self.parents.len() - depth..]
    }

    pub(crate) fn descendant<'b>(
        &'b self,
        path: &'b ResolvedPath,
    ) -> Result<TreePath<'b>, TreeObservation> {
        TreePath::<'b>::open(self.declared_anchor, self.anchor, path)
    }

    pub(crate) fn recheck_parent(&self) -> Result<TreeHandle, TreeObservation> {
        recheck_parents(
            self.declared_anchor,
            self.anchor,
            &self.ancestors,
            &self.parents,
        )
    }

    #[cfg(all(test, windows))]
    pub(crate) fn recheck_missing_after_test_hook(
        mut self,
        parent: TreeHandle,
        hook: impl FnOnce() -> io::Result<()>,
    ) -> Result<(), TreeObservation> {
        // NTFS denies renaming an ancestor while handles to its descendants are open.
        // Release those handles for the fixture while preserving every pre-sync identity.
        let expected = std::mem::take(&mut self.parents);
        let expected = expected
            .into_iter()
            .map(|entry| (entry.identity, entry.mount))
            .collect::<Vec<_>>();
        drop(parent);
        hook().map_err(|error| unavailable(self.path.as_path(), error))?;
        let current = recheck_parent_chain(
            self.declared_anchor,
            self.anchor,
            &self.ancestors,
            |index, current, path| {
                let (identity, mount) = &expected[index];
                if current.directory && &current.identity == identity && &current.mount == mount {
                    Ok(())
                } else {
                    Err(changed(path))
                }
            },
        )?;
        if self.lookup(&current)?.is_some() {
            return Err(changed(self.path.as_path()));
        }
        Ok(())
    }

    /// Rechecks the chain before obtaining the directory handle used for mutation and sync.
    pub(crate) fn recheck_writable_parent(&self) -> Result<TreeHandle, TreeObservation> {
        let parent = self.recheck_parent()?;
        #[cfg(windows)]
        {
            let path = self.path.as_path().parent().expect("tree has a parent");
            let writable = if let Some((name, ancestors)) = self.ancestors.split_last() {
                let grandparent = recheck_parents(
                    self.declared_anchor,
                    self.anchor,
                    ancestors,
                    &self.parents[..self.parents.len() - 1],
                )?;
                grandparent.open_writable_directory(name)
            } else {
                TreeHandle::open_writable_anchor(self.anchor.as_path())
            }
            .map_err(|error| at(path, error))?;
            require_same(&parent, &writable, path)?;
            require_same(&writable, &self.recheck_parent()?, path)?;
            return Ok(writable);
        }
        #[cfg(not(windows))]
        Ok(parent)
    }

    pub(crate) fn recheck_writable_directory(
        &self,
        expected: &TreeHandle,
    ) -> Result<TreeHandle, TreeObservation> {
        let path = self.path.as_path();
        let parent = self.recheck_parent()?;
        #[cfg(windows)]
        let directory = parent
            .open_writable_directory(self.name)
            .map_err(|error| at(path, error))?;
        #[cfg(not(windows))]
        let directory = required(self.lookup(&parent)?, path)?;
        require_same(expected, &directory, path)?;
        #[cfg(windows)]
        require_same(
            &directory,
            &required(self.lookup(&self.recheck_parent()?)?, path)?,
            path,
        )?;
        require_directory(&directory, path)?;
        Ok(directory)
    }

    pub(crate) fn lookup(
        &self,
        parent: &TreeHandle,
    ) -> Result<Option<TreeHandle>, TreeObservation> {
        lookup(parent, self.name, self.path.as_path())
    }
}

fn open_anchor(declared: &Path, canonical: &ResolvedPath) -> Result<TreeHandle, TreeObservation> {
    let current = std::fs::canonicalize(declared).map_err(|error| unavailable(declared, error))?;
    let current = ResolvedPath::from_platform_canonicalized(current)
        .map_err(|error| unavailable(declared, io::Error::other(error)))?;
    if current.as_path().as_os_str() != canonical.as_path().as_os_str() {
        return Err(changed(declared));
    }
    TreeHandle::open_anchor(canonical.as_path()).map_err(|error| at(canonical.as_path(), error))
}

fn recheck_parents(
    declared: &Path,
    anchor: &ResolvedPath,
    names: &[&OsStr],
    retained: &[TreeHandle],
) -> Result<TreeHandle, TreeObservation> {
    recheck_parent_chain(declared, anchor, names, |index, current, path| {
        require_same(&retained[index], current, path)
    })
}

fn recheck_parent_chain(
    declared: &Path,
    anchor: &ResolvedPath,
    names: &[&OsStr],
    compare: impl Fn(usize, &TreeHandle, &Path) -> Result<(), TreeObservation>,
) -> Result<TreeHandle, TreeObservation> {
    let mut latest = open_anchor(declared, anchor)?;
    compare(0, &latest, anchor.as_path())?;
    let mut path = anchor.as_path().to_path_buf();
    for (index, name) in names.iter().enumerate() {
        path.push(name);
        latest = required(lookup(&latest, name, &path)?, &path)?;
        require_directory(&latest, &path)?;
        compare(index + 1, &latest, &path)?;
    }
    Ok(latest)
}

pub(crate) fn lookup(
    parent: &TreeHandle,
    name: &OsStr,
    path: &Path,
) -> Result<Option<TreeHandle>, TreeObservation> {
    if !name.to_str().is_some_and(is_native_tree_component) {
        return Err(at(path, EntryError::Unsafe(UnsafeTreeEntry::InvalidName)));
    }
    let listed = parent
        .names()
        .map_err(|error| at(path, error))?
        .iter()
        .any(|entry| entry == name);
    match parent.open_child(name) {
        Ok(entry) if listed => Ok(Some(entry)),
        Ok(_) => Err(at(path, EntryError::Unsafe(UnsafeTreeEntry::NameAlias))),
        Err(EntryError::Io(error)) if error.kind() == io::ErrorKind::NotFound && !listed => {
            Ok(None)
        }
        Err(error) => Err(at(path, error)),
    }
}

fn required(entry: Option<TreeHandle>, path: &Path) -> Result<TreeHandle, TreeObservation> {
    entry.ok_or_else(|| changed(path))
}

fn require_directory(entry: &TreeHandle, path: &Path) -> Result<(), TreeObservation> {
    if !entry.directory {
        return Err(at(path, EntryError::Unsafe(UnsafeTreeEntry::SpecialEntry)));
    }
    Ok(())
}

pub(crate) fn require_same(
    original: &TreeHandle,
    current: &TreeHandle,
    path: &Path,
) -> Result<(), TreeObservation> {
    if original.identity != current.identity
        || original.directory != current.directory
        || original.mount != current.mount
    {
        return Err(changed(path));
    }
    Ok(())
}

struct DirectoryFrame {
    handle: TreeHandle,
    relative: Vec<String>,
    names: Vec<OsString>,
    next: usize,
    observed_children: Vec<usize>,
}

impl DirectoryFrame {
    fn open(
        handle: TreeHandle,
        relative: Vec<String>,
        path: &Path,
    ) -> Result<Self, TreeObservation> {
        handle
            .require_primary_payload()
            .map_err(|error| at(path, error))?;
        let names = sorted_names(&handle, path)?;
        Ok(Self {
            handle,
            relative,
            names,
            next: 0,
            observed_children: Vec::new(),
        })
    }
}

fn walk_tree(
    root: TreeHandle,
    path: &Path,
    visit: &mut impl FnMut(&Path),
) -> Result<CompleteTree, TreeObservation> {
    let mut stack = vec![DirectoryFrame::open(root, Vec::new(), path)?];
    let mut entries = Vec::<ObservedEntry>::new();
    let root = loop {
        let current = stack.last_mut().expect("tree walk retains its root");
        let current_path = path.join(current.relative.iter().collect::<PathBuf>());
        if let Some(name) = current.names.get(current.next) {
            current.next += 1;
            let child_path = current_path.join(name);
            let component = name
                .to_str()
                .filter(|name| is_native_tree_component(name))
                .ok_or_else(|| {
                    at(
                        &child_path,
                        EntryError::Unsafe(UnsafeTreeEntry::InvalidName),
                    )
                })?;
            let mut relative = current.relative.clone();
            relative.push(component.to_owned());
            let mut child = current
                .handle
                .open_child(name)
                .map_err(|error| at(&child_path, error))?;
            if child.directory {
                stack.push(DirectoryFrame::open(child, relative, &child_path)?);
            } else {
                let entry = read_file(
                    &mut child,
                    &current.handle,
                    name,
                    relative,
                    &child_path,
                    visit,
                )?;
                current.observed_children.push(entries.len());
                entries.push(entry);
            }
            continue;
        }

        visit(&current_path);
        if current.names != sorted_names(&current.handle, &current_path)? {
            return Err(changed(&current_path));
        }
        current
            .handle
            .require_primary_payload()
            .map_err(|error| at(&current_path, error))?;
        for index in &current.observed_children {
            let entry = &entries[*index];
            let name = entry.entry.path.last().expect("child has a component");
            let child_path = current_path.join(name);
            let child = current
                .handle
                .open_child(OsStr::new(name))
                .map_err(|error| at(&child_path, error))?;
            if child.identity != entry.identity {
                return Err(changed(&child_path));
            }
        }

        let directory = stack.pop().expect("directory frame exists");
        let entry = TreeEntry {
            path: directory.relative,
            kind: TreeEntryKind::Directory,
        };
        let Some(parent) = stack.last_mut() else {
            entries.push(ObservedEntry {
                identity: directory.handle.identity.clone(),
                entry,
            });
            break directory.handle;
        };
        parent.observed_children.push(entries.len());
        entries.push(ObservedEntry {
            identity: directory.handle.identity,
            entry,
        });
    };
    entries.sort_by(|left, right| left.entry.path.cmp(&right.entry.path));
    let manifest = TreeManifest::from_observed_entries(
        entries.iter().map(|entry| entry.entry.clone()).collect(),
    )
    .map_err(|error| unavailable(path, io::Error::other(error)))?;
    Ok(CompleteTree {
        manifest,
        removal_inventory: RemovalInventory(entries),
        root: Box::new(root),
    })
}

pub(crate) fn sorted_names(
    handle: &TreeHandle,
    path: &Path,
) -> Result<Vec<OsString>, TreeObservation> {
    let mut names = handle.names().map_err(|error| at(path, error))?;
    names.sort_unstable();
    if names.windows(2).any(|pair| pair[0] == pair[1]) {
        return Err(changed(path));
    }
    Ok(names)
}

pub(crate) fn read_file(
    file: &mut TreeHandle,
    parent: &TreeHandle,
    name: &OsStr,
    relative: Vec<String>,
    path: &Path,
    visit: &mut impl FnMut(&Path),
) -> Result<ObservedEntry, TreeObservation> {
    file.require_primary_payload()
        .map_err(|error| at(path, error))?;
    let before = file
        .file
        .metadata()
        .map_err(|error| unavailable(path, error))?;
    let mut digest = Sha256::new();
    let count = io::copy(&mut file.file, &mut digest).map_err(|error| unavailable(path, error))?;
    visit(path);
    let current = parent.open_child(name).map_err(|error| at(path, error))?;
    require_same(file, &current, path)?;
    current
        .require_primary_payload()
        .map_err(|error| at(path, error))?;
    let after = current
        .file
        .metadata()
        .map_err(|error| unavailable(path, error))?;
    if count != before.len()
        || count != after.len()
        || before
            .modified()
            .map_err(|error| unavailable(path, error))?
            != after.modified().map_err(|error| unavailable(path, error))?
    {
        return Err(changed(path));
    }
    let fingerprint = ContentFingerprint::parse(format!("sha256:{:x}", digest.finalize()))
        .expect("generated file digest has canonical SHA-256 spelling");
    Ok(ObservedEntry {
        identity: file.identity.clone(),
        entry: TreeEntry {
            path: relative,
            kind: TreeEntryKind::File(fingerprint),
        },
    })
}

pub(crate) fn at(path: &Path, error: EntryError) -> TreeObservation {
    match error {
        EntryError::ChangedIdentity => changed(path),
        EntryError::Unsafe(reason) => TreeObservation::Unsafe {
            path: path.to_owned(),
            reason,
        },
        EntryError::Io(source) => unavailable(path, source),
    }
}

fn unavailable(path: &Path, source: io::Error) -> TreeObservation {
    TreeObservation::Unavailable {
        path: path.to_owned(),
        source,
    }
}

fn changed(path: &Path) -> TreeObservation {
    unavailable(
        path,
        io::Error::other("tree association, contents, or membership changed during observation"),
    )
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos", windows)))]
mod tests;
