//! Fail closed until native evidence establishes the required filesystem semantics.

use std::ffi::{OsStr, OsString};
use std::fs::{File, Metadata};
use std::io;
use std::path::Path;

use super::{EntryError, MountIdentity};

fn unsupported() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "directory-tree observation is unverified on this platform",
    )
}

pub(super) fn open_anchor(_: &Path) -> Result<File, EntryError> {
    Err(unsupported().into())
}
pub(super) fn open_child(_: &File, _: &OsStr) -> Result<File, EntryError> {
    Err(unsupported().into())
}
pub(super) fn verify_volume(_: &File) -> Result<MountIdentity, EntryError> {
    Err(unsupported().into())
}
pub(super) fn link_count(_: &File, _: &Metadata) -> io::Result<u64> {
    Err(unsupported())
}
pub(super) fn names(_: &File) -> Result<Vec<OsString>, EntryError> {
    Err(unsupported().into())
}
pub(super) fn require_primary_payload(_: &File) -> Result<(), EntryError> {
    Err(unsupported().into())
}
