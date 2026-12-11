//! Provisional APFS primitives for native validation before enablement.

use std::ffi::{OsStr, OsString};
use std::fs::{File, Metadata};
use std::io;
use std::mem::MaybeUninit;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use rustix::fs::{AtFlags, CWD, Dir, FileType, Mode, OFlags, openat, statat};
use rustix::io::Errno;

pub(super) use super::unix_mutation::{
    create_directory, create_file, delete_handle, publish_child, remove_child,
};
use super::{EntryError, MountIdentity, UnsafeTreeEntry};

pub(super) fn require_mutation_capability(_: &File, _: bool) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "APFS Directory Copy mutation and durability capabilities require native conformance",
    ))
}

pub(super) fn sync_directory(directory: &File) -> io::Result<()> {
    // SAFETY: The descriptor is live and F_FULLFSYNC takes no further arguments.
    if unsafe { libc::fcntl(directory.as_raw_fd(), libc::F_FULLFSYNC) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub(super) fn open_anchor(path: &Path) -> Result<File, EntryError> {
    openat(
        CWD,
        path,
        OFlags::RDONLY
            | OFlags::DIRECTORY
            | OFlags::NOFOLLOW
            | OFlags::CLOEXEC
            | OFlags::from_bits_retain(libc::O_NOFOLLOW_ANY as _),
        Mode::empty(),
    )
    .map(File::from)
    .map_err(open_error)
}

pub(super) fn open_child(parent: &File, name: &OsStr) -> Result<File, EntryError> {
    let before = statat(parent, name, AtFlags::SYMLINK_NOFOLLOW).map_err(open_error)?;
    let kind = match FileType::from_raw_mode(before.st_mode) {
        FileType::Directory => OFlags::DIRECTORY,
        FileType::RegularFile => OFlags::NONBLOCK,
        FileType::Symlink => return Err(EntryError::Unsafe(UnsafeTreeEntry::LinkOrReparsePoint)),
        _ => return Err(EntryError::Unsafe(UnsafeTreeEntry::SpecialEntry)),
    };
    let parent_mount = verify_volume(parent)?;
    if before.st_dev as u64 != parent_mount.native_id {
        return Err(EntryError::Unsafe(UnsafeTreeEntry::MountBoundary));
    }
    #[cfg(test)]
    tests::before_child_open();
    let file = File::from(
        openat(
            parent,
            name,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | kind,
            Mode::empty(),
        )
        .map_err(open_error)?,
    );
    let after = file.metadata()?;
    if before.st_ino != after.ino() || u32::from(before.st_mode) != after.mode() {
        return Err(io::Error::other("APFS entry changed while opening").into());
    }
    if verify_volume(&file)? != parent_mount {
        return Err(EntryError::Unsafe(UnsafeTreeEntry::MountBoundary));
    }
    Ok(file)
}

fn open_error(error: Errno) -> EntryError {
    if error == Errno::LOOP {
        return EntryError::Unsafe(UnsafeTreeEntry::LinkOrReparsePoint);
    }
    io::Error::from(error).into()
}

pub(super) fn verify_volume(file: &File) -> Result<MountIdentity, EntryError> {
    let mut volume = MaybeUninit::<libc::statfs>::zeroed();
    // SAFETY: The retained file and the output storage are valid throughout fstatfs.
    if unsafe { libc::fstatfs(file.as_raw_fd(), volume.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    // SAFETY: Successful fstatfs initialized the volume structure.
    let volume = unsafe { volume.assume_init() };
    let mount_path = native_string(&volume.f_mntonname);
    if volume.f_flags & libc::MNT_LOCAL as u32 == 0
        || native_string(&volume.f_fstypename) != "apfs"
        || !Path::new(&mount_path).is_absolute()
    {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "directory tree requires a verified local APFS mount",
        )
        .into());
    }
    Ok(MountIdentity {
        native_id: file.metadata()?.dev(),
        mount_path,
    })
}

fn native_string(value: &[libc::c_char]) -> OsString {
    let bytes = value
        .iter()
        .take_while(|byte| **byte != 0)
        .map(|byte| *byte as u8)
        .collect::<Vec<_>>();
    OsStr::from_bytes(&bytes).to_owned()
}

pub(super) fn link_count(_: &File, metadata: &Metadata) -> io::Result<u64> {
    Ok(metadata.nlink())
}

pub(super) fn names(file: &File) -> Result<Vec<OsString>, EntryError> {
    let mut names = Vec::new();
    for entry in Dir::read_from(file).map_err(io::Error::from)? {
        let entry = entry.map_err(io::Error::from)?;
        let name = entry.file_name().to_bytes();
        if !matches!(name, b"." | b"..") {
            names.push(OsStr::from_bytes(name).to_owned());
        }
    }
    Ok(names)
}

pub(super) fn require_primary_payload(file: &File) -> Result<(), EntryError> {
    let mut names = vec![0; 65536];
    // SAFETY: The handle is live and the initialized name list is writable for the supplied length.
    let length = unsafe {
        libc::flistxattr(
            file.as_raw_fd(),
            names.as_mut_ptr().cast(),
            names.len(),
            libc::XATTR_SHOWCOMPRESSION,
        )
    };
    if length < 0 {
        return Err(io::Error::last_os_error().into());
    }
    for name in names[..length as usize]
        .split(|byte| *byte == 0)
        .filter(|name| !name.is_empty())
    {
        if name != b"com.apple.system.Security" {
            return Err(EntryError::Unsafe(UnsafeTreeEntry::ExtraPayload));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
