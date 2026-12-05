//! Read-only, retained-handle primitives for complete directory-tree observation.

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

impl TreeHandle {
    pub(crate) fn open_anchor(path: &Path) -> Result<Self, EntryError> {
        let mut entry = Self::check(platform::open_anchor(path)?)?;
        entry.mount = Some(platform::verify_volume(&entry.file)?);
        if !entry.directory {
            return Err(EntryError::Unsafe(UnsafeTreeEntry::SpecialEntry));
        }
        Ok(entry)
    }

    pub(crate) fn open_child(&self, name: &OsStr) -> Result<Self, EntryError> {
        Self::check(platform::open_child(&self.file, name)?)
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
}
