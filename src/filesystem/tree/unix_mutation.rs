use std::ffi::OsStr;
use std::fs::File;
use std::io;

use rustix::fs::{AtFlags, Mode, OFlags, RenameFlags, mkdirat, openat, renameat_with, unlinkat};

use super::{EntryError, platform};

pub(super) fn create_directory(parent: &File, name: &OsStr) -> Result<File, EntryError> {
    mkdirat(parent, name, Mode::RWXU).map_err(io::Error::from)?;
    let directory = platform::open_child(parent, name)?;
    if !directory.metadata()?.is_dir() {
        return Err(io::Error::other("new directory was substituted").into());
    }
    Ok(directory)
}

pub(super) fn create_file(parent: &File, name: &OsStr) -> Result<File, EntryError> {
    let mode = Mode::RUSR | Mode::WUSR;
    let file = File::from(
        openat(
            parent,
            name,
            OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::RDWR,
            mode,
        )
        .map_err(io::Error::from)?,
    );
    Ok(file)
}

pub(super) fn delete_handle(_: &File, _: &OsStr, _: bool) -> io::Result<Option<File>> {
    Ok(None)
}

pub(super) fn remove_child(
    parent: &File,
    name: &OsStr,
    _: &File,
    is_directory: bool,
) -> io::Result<()> {
    let flags = if is_directory {
        AtFlags::REMOVEDIR
    } else {
        AtFlags::empty()
    };
    unlinkat(parent, name, flags).map_err(io::Error::from)
}

pub(super) fn publish_child(parent: &File, old: &OsStr, _: &File, new: &OsStr) -> io::Result<()> {
    renameat_with(parent, old, parent, new, RenameFlags::NOREPLACE).map_err(io::Error::from)
}
