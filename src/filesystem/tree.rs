//! Retained-handle primitives for complete directory-tree observation and mutation.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io;
use std::path::Path;

use super::EntryIdentity;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
use linux as platform;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as platform;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
use macos as platform;
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
mod unverified;
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
use unverified as platform;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod unix_mutation;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum UnsafeTreeEntry {
    LinkOrReparsePoint,
    MountBoundary,
    SpecialEntry,
    MultipleLinks,
    ExtraPayload,
    InvalidName,
    NameAlias,
}

#[derive(Debug)]
pub(crate) enum EntryError {
    Unsafe(UnsafeTreeEntry),
    ChangedIdentity,
    Io(io::Error),
}

impl From<io::Error> for EntryError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

#[derive(Debug)]
pub(crate) struct TreeHandle {
    pub(crate) file: File,
    pub(crate) identity: EntryIdentity,
    pub(crate) directory: bool,
    pub(crate) mount: Option<MountIdentity>,
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) struct MountIdentity {
    native_id: u64,
    #[cfg(target_os = "macos")]
    mount_path: OsString,
}

/// Flushes a verified local NTFS directory without following its final entry.
#[cfg(windows)]
pub(crate) fn flush_ntfs_directory(path: &Path) -> io::Result<()> {
    let handle = TreeHandle::open_writable_anchor(path).map_err(|error| match error {
        EntryError::Io(source) => source,
        error => io::Error::other(format!("cannot verify directory for flush: {error:?}")),
    })?;
    if !handle.directory {
        return Err(io::Error::other(
            "cannot flush a non-directory as a directory",
        ));
    }
    handle.sync_directory()
}

impl TreeHandle {
    pub(crate) fn open_anchor(path: &Path) -> Result<Self, EntryError> {
        Self::check_anchor(platform::open_anchor(path)?)
    }

    #[cfg(windows)]
    pub(crate) fn open_writable_anchor(path: &Path) -> Result<Self, EntryError> {
        Self::check_anchor(platform::open_writable_anchor(path)?)
    }

    fn check_anchor(file: File) -> Result<Self, EntryError> {
        let mut entry = Self::check(file)?;
        entry.mount = Some(platform::verify_volume(&entry.file)?);
        if !entry.directory {
            return Err(EntryError::Unsafe(UnsafeTreeEntry::SpecialEntry));
        }
        Ok(entry)
    }

    pub(crate) fn open_child(&self, name: &OsStr) -> Result<Self, EntryError> {
        Self::check(platform::open_child(&self.file, name)?)
    }

    /// Provides a no-follow regular-file identity for claim inspection when required by the platform.
    pub(crate) fn inspect_regular_claim(
        &self,
        name: &OsStr,
    ) -> Result<Option<EntryIdentity>, EntryError> {
        #[cfg(target_os = "macos")]
        {
            macos::inspect_regular_claim(&self.file, name)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = name;
            Ok(None)
        }
    }

    #[cfg(windows)]
    pub(crate) fn open_writable_directory(&self, name: &OsStr) -> Result<Self, EntryError> {
        Self::check(super::windows::open_writable_tree_directory(
            &self.file, name,
        )?)
    }

    fn check(file: File) -> Result<Self, EntryError> {
        let metadata = file.metadata()?;
        let kind = super::classify_nofollow_entry(&metadata);
        if kind.is_link_or_reparse_point() {
            return Err(EntryError::Unsafe(UnsafeTreeEntry::LinkOrReparsePoint));
        }
        let directory = match kind {
            super::NoFollowEntryKind::Directory => true,
            super::NoFollowEntryKind::RegularFile => {
                if platform::link_count(&file, &metadata)? != 1 {
                    return Err(EntryError::Unsafe(UnsafeTreeEntry::MultipleLinks));
                }
                false
            }
            _ => return Err(EntryError::Unsafe(UnsafeTreeEntry::SpecialEntry)),
        };
        let identity = EntryIdentity::from_file(&file)?;
        Ok(Self {
            file,
            identity,
            directory,
            mount: None,
        })
    }

    pub(crate) fn names(&self) -> Result<Vec<OsString>, EntryError> {
        platform::names(&self.file)
    }

    pub(crate) fn require_primary_payload(&self) -> Result<(), EntryError> {
        platform::require_primary_payload(&self.file)
    }

    pub(crate) fn require_mutation_capability(&self, write: bool) -> Result<(), EntryError> {
        platform::verify_volume(&self.file)?;
        platform::require_mutation_capability(&self.file, write)?;
        Ok(())
    }

    pub(crate) fn require_publication_capability(&self) -> Result<(), EntryError> {
        self.require_mutation_capability(true)?;
        #[cfg(target_os = "macos")]
        macos::require_publication_capability(&self.file)?;
        Ok(())
    }

    pub(crate) fn create_directory(&self, name: &OsStr) -> Result<Self, EntryError> {
        #[cfg(test)]
        crate::test_support::assert_mutation_allowed();
        Self::check(platform::create_directory(&self.file, name)?)
    }

    pub(crate) fn create_file(&self, name: &OsStr) -> Result<Self, EntryError> {
        #[cfg(test)]
        crate::test_support::assert_mutation_allowed();
        Self::check(platform::create_file(&self.file, name)?)
    }

    pub(crate) fn set_staged_permissions(&self) -> io::Result<()> {
        #[cfg(test)]
        crate::test_support::assert_mutation_allowed();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let mode = if self.directory { 0o700 } else { 0o600 };
            if self.file.metadata()?.permissions().mode() & 0o7777 != mode {
                self.file
                    .set_permissions(std::fs::Permissions::from_mode(mode))?;
            }
        }
        Ok(())
    }

    pub(crate) fn prepare_removal(&self, name: &OsStr, entry: Self) -> Result<Self, EntryError> {
        let Some(file) = platform::delete_handle(&self.file, name, entry.directory)? else {
            return Ok(entry);
        };
        let current = Self::check(file)?;
        if entry.directory != current.directory || entry.identity != current.identity {
            return Err(EntryError::ChangedIdentity);
        }
        Ok(current)
    }

    pub(crate) fn remove_child(&self, name: &OsStr, entry: Self) -> io::Result<()> {
        #[cfg(test)]
        crate::test_support::assert_mutation_allowed();
        platform::remove_child(&self.file, name, &entry.file, entry.directory)
    }

    pub(crate) fn publish_child(
        &self,
        old_name: &OsStr,
        entry: Self,
        new_name: &OsStr,
    ) -> io::Result<()> {
        #[cfg(test)]
        crate::test_support::assert_mutation_allowed();
        platform::publish_child(&self.file, old_name, &entry.file, new_name)
    }

    pub(crate) fn sync_directory(&self) -> io::Result<()> {
        platform::sync_directory(&self.file)
    }

    pub(crate) fn sync_file(&self) -> io::Result<()> {
        #[cfg(target_os = "macos")]
        return macos::sync_file(&self.file);
        #[cfg(not(target_os = "macos"))]
        self.file.sync_all()
    }
}
