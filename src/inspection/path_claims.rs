//! Checks fixed path claims without reading file contents or walking a Target subtree.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};

use crate::domain::ids::FullyQualifiedResourceId;
use crate::domain::path_claims::{ClaimContext, FileClaim, ProtectedClaim};
use crate::domain::paths::{ResolvedPath, is_native_tree_component};
use crate::filesystem::EntryIdentity;
use crate::filesystem::tree::{EntryError, MountIdentity, TreeHandle, UnsafeTreeEntry};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ClaimIssueKind {
    Overlap,
    Unavailable,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ClaimIssue {
    pub(crate) file: FileClaim,
    pub(crate) other: PathBuf,
    pub(crate) kind: ClaimIssueKind,
}

#[derive(Clone, Copy)]
enum ClaimAccess {
    Execution,
    ReadOnly,
}

impl ClaimContext {
    pub(crate) fn lexical_issues(&self) -> Vec<ClaimIssue> {
        self.files
            .iter()
            .flat_map(|file| self.lexical_issues_for(file))
            .collect()
    }

    fn relevant_files<'a>(&'a self, file: &'a FileClaim) -> impl Iterator<Item = &'a FileClaim> {
        self.files.iter().filter(move |other| {
            *other != file
                && (file.kind.tree()
                    || other.kind.tree()
                    || file.kind.temporary()
                    || other.kind.temporary())
        })
    }

    fn lexical_issues_for<'a>(
        &'a self,
        file: &'a FileClaim,
    ) -> impl Iterator<Item = ClaimIssue> + 'a {
        let files = self
            .relevant_files(file)
            .filter(move |other| file.overlaps(other))
            .map(move |other| issue(file, other.path.as_path(), ClaimIssueKind::Overlap));
        let protected = self
            .protected
            .iter()
            .filter(move |_| file.kind.tree() || file.kind.temporary())
            .filter_map(move |other| other.lexical_overlap(&file.path))
            .map(move |path| issue(file, path.as_path(), ClaimIssueKind::Overlap));
        files.chain(protected)
    }

    /// Reopens the fixed claim set at the boundary that consumes this proof.
    pub(crate) fn verify_disjoint(&self, file: &FileClaim) -> Result<(), ClaimIssue> {
        self.verify_claim(
            file,
            self.relevant_files(file),
            file.kind.tree() || file.kind.temporary(),
            ClaimAccess::Execution,
        )
    }

    /// An unmanaged effect needs proof against every file and protected claim.
    pub(crate) fn verify_adoption_claim(&self, file: &FileClaim) -> Result<(), ClaimIssue> {
        self.verify_claim(
            file,
            self.files.iter().filter(|other| *other != file),
            true,
            ClaimAccess::Execution,
        )
    }

    /// File prerequisites need exact no-follow evidence and keep all other Target claims lexical.
    pub(crate) fn verify_update_prerequisite_claim(
        &self,
        file: &FileClaim,
        required: &BTreeSet<FullyQualifiedResourceId>,
    ) -> Result<(), ClaimIssue> {
        let competitors = || self.files.iter().filter(|other| *other != file);
        if let Some(other) = competitors().find(|other| file.overlaps(other)) {
            return Err(issue(file, other.path.as_path(), ClaimIssueKind::Overlap));
        }
        self.verify_claim(
            file,
            competitors().filter(|other| required.contains(&other.resource_id)),
            true,
            ClaimAccess::ReadOnly,
        )
    }

    fn verify_claim<'a>(
        &'a self,
        file: &'a FileClaim,
        competitors: impl Iterator<Item = &'a FileClaim>,
        check_protected: bool,
        access: ClaimAccess,
    ) -> Result<(), ClaimIssue> {
        if !self.files.contains(file) {
            return Err(issue(
                file,
                file.path.as_path(),
                ClaimIssueKind::Unavailable,
            ));
        }
        if let Some(conflict) = self.lexical_issues_for(file).next() {
            return Err(conflict);
        }
        let mut files = competitors.peekable();
        if !check_protected && files.peek().is_none() {
            return Ok(());
        }
        let path = file.path.as_path();
        let first = self
            .trace(path, access)
            .map_err(|()| issue(file, path, ClaimIssueKind::Unavailable))?;
        let mut file_traces = Vec::new();
        for other in files {
            let other_path = other.path.as_path();
            let second = self
                .trace(other_path, access)
                .map_err(|()| issue(file, other_path, ClaimIssueKind::Unavailable))?;
            compare(file, other_path, &first, &second, true)?;
            file_traces.push((other_path, second));
        }
        let mut protected_traces = Vec::new();
        if check_protected {
            for other in &self.protected {
                let pair = self
                    .trace_protected_pair(path, other, access)
                    .map_err(|()| issue(file, &other.declared, ClaimIssueKind::Unavailable))?;
                compare(file, &other.declared, &pair.0, &pair.1, other.directory)?;
                protected_traces.push((other, pair));
            }
        }
        for (other, before) in file_traces
            .into_iter()
            .chain(std::iter::once((path, first)))
        {
            if self.trace(other, access).as_ref() != Ok(&before) {
                return Err(issue(file, other, ClaimIssueKind::Unavailable));
            }
        }
        for (other, before) in protected_traces {
            if self.trace_protected_pair(path, other, access).as_ref() != Ok(&before) {
                return Err(issue(file, &other.declared, ClaimIssueKind::Unavailable));
            }
        }
        Ok(())
    }

    /// Proves a reserved sibling is absent with its parent chain intact.
    pub(crate) fn verify_reserved_absence(&self, file: &FileClaim) -> Result<(), ClaimIssue> {
        let path = file.path.as_path();
        let failure = || issue(file, path, ClaimIssueKind::Unavailable);
        let first = self
            .trace(path, ClaimAccess::Execution)
            .map_err(|()| failure())?;
        if !first
            .absent
            .as_ref()
            .is_some_and(|(_, suffix)| suffix.components().count() == 1)
            || self.trace(path, ClaimAccess::Execution).as_ref() != Ok(&first)
        {
            return Err(failure());
        }
        Ok(())
    }

    fn trace_protected_pair(
        &self,
        target: &Path,
        other: &ProtectedClaim,
        access: ClaimAccess,
    ) -> Result<(Trace, Trace), ()> {
        let bind = || {
            if other.store {
                canonical(&other.declared)
            } else {
                bind_protected_path(&other.declared)
            }
        };
        let physical = bind()?;
        // Walk both sides from their shared prefix.
        // If home itself crosses a mount here, its physical ancestry relative to the protected path is unproved.
        let root = self
            .canonical_home
            .as_path()
            .ancestors()
            .find(|prefix| prefix.is_absolute() && physical.as_path().starts_with(prefix))
            .ok_or(())?;
        let target = trace(root, target, true, access)?;
        let trace = trace(root, physical.as_path(), false, access)?;
        if bind()? != physical {
            return Err(());
        }
        if trace.entry.is_some() && trace.directory != other.directory {
            return Err(());
        }
        if other.store && !trace.directory {
            return Err(());
        }
        Ok((target, trace))
    }

    fn trace(&self, path: &Path, access: ClaimAccess) -> Result<Trace, ()> {
        if canonical(self.declared_home.as_path())? != self.canonical_home {
            return Err(());
        }
        trace(self.canonical_home.as_path(), path, true, access)
    }
}

fn canonical(path: &Path) -> Result<ResolvedPath, ()> {
    let physical = std::fs::canonicalize(path).map_err(|_| ())?;
    ResolvedPath::from_platform_canonicalized(physical).map_err(|_| ())
}

fn bind_protected_path(declared: &Path) -> Result<ResolvedPath, ()> {
    let mut missing = Vec::new();
    let mut current = declared;
    loop {
        match std::fs::symlink_metadata(current) {
            Ok(_) => {
                let mut physical = canonical(current)?.into_path_buf();
                physical.extend(missing.into_iter().rev());
                return ResolvedPath::new(physical).map_err(|_| ());
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                missing.push(current.file_name().ok_or(())?);
                current = current.parent().ok_or(())?;
            }
            Err(_) => return Err(()),
        }
    }
}

#[derive(Debug, Eq, PartialEq)]
struct Trace {
    path: PathBuf,
    mount: Option<MountIdentity>,
    parents: Vec<EntryIdentity>,
    entry: Option<EntryIdentity>,
    directory: bool,
    absent: Option<(EntryIdentity, PathBuf)>,
}

fn trace(
    root: &Path,
    path: &Path,
    allow_terminal_link: bool,
    access: ClaimAccess,
) -> Result<Trace, ()> {
    let mut parent = TreeHandle::open_anchor(root).map_err(|_| ())?;
    let relative = path.strip_prefix(root).map_err(|_| ())?;
    let mut trace = Trace {
        path: path.to_owned(),
        mount: parent.mount.take(),
        parents: Vec::new(),
        entry: Some(parent.identity.clone()),
        directory: true,
        absent: None,
    };
    let mut components = relative.iter().peekable();
    while let Some(name) = components.next() {
        if !parent.directory || !name.to_str().is_some_and(is_native_tree_component) {
            return Err(());
        }
        let listed = parent
            .names()
            .map_err(|_| ())?
            .iter()
            .any(|entry| entry == name);
        let terminal = components.peek().is_none();
        trace.parents.push(parent.identity.clone());
        if terminal
            && matches!(access, ClaimAccess::ReadOnly)
            && let Some(identity) = parent.inspect_regular_claim(name).map_err(|_| ())?
        {
            if !listed {
                return Err(());
            }
            trace.entry = Some(identity);
            trace.directory = false;
            break;
        }
        match parent.open_child(name) {
            Ok(entry) if listed => {
                trace.entry = Some(entry.identity.clone());
                trace.directory = entry.directory;
                parent = entry;
            }
            Err(EntryError::Io(error)) if error.kind() == io::ErrorKind::NotFound && !listed => {
                trace.entry = None;
                trace.directory = false;
                trace.absent = Some((
                    parent.identity,
                    std::iter::once(name).chain(components).collect(),
                ));
                break;
            }
            Err(EntryError::Unsafe(UnsafeTreeEntry::LinkOrReparsePoint))
                if terminal && listed && allow_terminal_link =>
            {
                trace.entry = None;
                trace.directory = false;
            }
            _ => return Err(()),
        }
    }
    Ok(trace)
}

fn compare(
    file: &FileClaim,
    other: &Path,
    first: &Trace,
    second: &Trace,
    second_directory: bool,
) -> Result<(), ClaimIssue> {
    if second.path.starts_with(&first.path)
        || (second_directory && first.path.starts_with(&second.path))
        || first.entry.as_ref().is_some_and(|entry| {
            second.entry.as_ref() == Some(entry) || second.parents.contains(entry)
        })
        || (second_directory
            && second
                .entry
                .as_ref()
                .is_some_and(|entry| first.parents.contains(entry)))
    {
        return Err(issue(file, other, ClaimIssueKind::Overlap));
    }
    // Two missing names under the same retained parent need a name comparison.
    if let (Some((left, left_name)), Some((right, right_name))) = (&first.absent, &second.absent)
        && left == right
    {
        match distinct_missing(left_name, right_name) {
            Some(true) => {}
            Some(false) => return Err(issue(file, other, ClaimIssueKind::Overlap)),
            None => return Err(issue(file, other, ClaimIssueKind::Unavailable)),
        }
    }
    Ok(())
}

fn distinct_missing(left: &Path, right: &Path) -> Option<bool> {
    let left = left.iter().next().unwrap_or(OsStr::new(""));
    let right = right.iter().next().unwrap_or(OsStr::new(""));
    if cfg!(target_os = "linux") {
        // Listing the retained parent has already ruled out ext4 casefold.
        return Some(left != right);
    }
    let (left, right) = (left.to_str()?, right.to_str()?);
    if cfg!(windows) {
        return distinct_missing_ntfs(left, right);
    }
    // Without a native comparison for missing names, prove only the simple ASCII case.
    if !left.is_ascii() || !right.is_ascii() {
        return None;
    }
    if left.eq_ignore_ascii_case(right) {
        return Some(false);
    }
    Some(true)
}

fn distinct_missing_ntfs(left: &str, right: &str) -> Option<bool> {
    if left.eq_ignore_ascii_case(right) {
        return Some(false);
    }
    // Listing the retained parent has already ruled out case-sensitive NTFS.
    // Its volume-specific uppercase table compares individual UTF-16 code units.
    let distinct_spelling = left.encode_utf16().count() != right.encode_utf16().count()
        || left
            .encode_utf16()
            .zip(right.encode_utf16())
            .any(|(left, right)| {
                left != right
                    && (ntfs_caseless_unit(left)
                        || ntfs_caseless_unit(right)
                        || stable_ntfs_uppercase(left)
                            .zip(stable_ntfs_uppercase(right))
                            .is_some_and(|(left, right)| left != right))
            });
    // Generated NTFS aliases use a numeric tilde suffix in their 8.3 basename.
    // Existing aliases are checked by retained lookup, including aliases set explicitly.
    let possible_alias = (could_be_generated_short_name(left) && !is_simple_short_name(right))
        || (could_be_generated_short_name(right) && !is_simple_short_name(left));
    (distinct_spelling && !possible_alias).then_some(true)
}

fn ntfs_caseless_unit(unit: u16) -> bool {
    // ASCII nonletters and the basic CJK unified ideographs have no case mappings.
    matches!(unit, 0x4e00..=0x9fff) || (unit < 128 && !(unit as u8).is_ascii_alphabetic())
}

fn stable_ntfs_uppercase(unit: u16) -> Option<u16> {
    // Use the stable single-unit ASCII and Latin-1 letter mappings shared by NTFS tables.
    // Other units may match a known letter on some volumes, so compare only two known mappings.
    match unit {
        0x0041..=0x005a | 0x00c0..=0x00d6 | 0x00d8..=0x00de => Some(unit),
        0x0061..=0x007a | 0x00e0..=0x00f6 | 0x00f8..=0x00fe => Some(unit - 0x20),
        _ => None,
    }
}

fn could_be_generated_short_name(name: &str) -> bool {
    short_name_parts(name).is_some_and(|(stem, _)| {
        stem.rsplit_once('~').is_some_and(|(_, suffix)| {
            !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit())
        })
    })
}

/// A reserved sibling uses the same native name class when a missing final name needs a proof.
pub(crate) fn use_short_temporary_name(target: &ResolvedPath) -> bool {
    cfg!(windows)
        && target
            .as_path()
            .file_name()
            .and_then(OsStr::to_str)
            .is_some_and(is_simple_short_name)
}

fn short_name_parts(name: &str) -> Option<(&str, &str)> {
    let (stem, extension) = name.split_once('.').unwrap_or((name, ""));
    (!stem.is_empty()
        && stem.encode_utf16().count() <= 8
        && extension.encode_utf16().count() <= 3
        && !extension.contains('.')
        && !name.contains(' '))
    .then_some((stem, extension))
}

fn is_simple_short_name(name: &str) -> bool {
    short_name_parts(name).is_some_and(|(stem, extension)| {
        stem.bytes()
            .chain(extension.bytes())
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'~'))
    })
}

fn issue(file: &FileClaim, other: &Path, kind: ClaimIssueKind) -> ClaimIssue {
    ClaimIssue {
        file: file.clone(),
        other: other.to_owned(),
        kind,
    }
}
