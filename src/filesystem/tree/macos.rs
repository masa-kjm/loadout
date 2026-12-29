//! Retained-handle primitives for local APFS.

use std::ffi::{OsStr, OsString};
use std::fs::{File, Metadata};
use std::io;
use std::mem::MaybeUninit;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use rustix::fs::{Access, AtFlags, CWD, Dir, FileType, Mode, OFlags, accessat, openat, statat};
use rustix::io::Errno;

pub(super) use super::unix_mutation::{
    create_directory, create_file, delete_handle, publish_child, remove_child,
};
use super::{EntryError, EntryIdentity, MountIdentity, UnsafeTreeEntry};

pub(super) fn require_mutation_capability(directory: &File, write: bool) -> io::Result<()> {
    let volume = local_apfs(directory)?;
    require_nodev(&volume)?;
    if volume.f_flags & libc::MNT_RDONLY as u32 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::ReadOnlyFilesystem,
            "APFS mount is read-only",
        ));
    }
    if write {
        accessat(
            directory,
            ".",
            Access::WRITE_OK | Access::EXEC_OK,
            AtFlags::EACCESS,
        )?;
    }
    Ok(())
}

pub(super) fn require_publication_capability(directory: &File) -> io::Result<()> {
    let capabilities = volume_capabilities(directory)?;
    let interfaces = libc::VOL_CAPABILITIES_INTERFACES;
    let exclusive_rename = libc::VOL_CAP_INT_RENAME_EXCL;
    if capabilities.valid[interfaces] & exclusive_rename == 0
        || capabilities.capabilities[interfaces] & exclusive_rename == 0
    {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "APFS Directory Copy requires exclusive rename support",
        ));
    }
    Ok(())
}

fn require_nodev(volume: &libc::statfs) -> io::Result<()> {
    if volume.f_flags & libc::MNT_NODEV as u32 == 0 {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "APFS Directory Copy requires a nodev mount to safely open file entries",
        ));
    }
    Ok(())
}

fn volume_capabilities(directory: &File) -> io::Result<libc::vol_capabilities_attr_t> {
    #[repr(C)]
    struct Response {
        length: u32,
        capabilities: libc::vol_capabilities_attr_t,
    }

    let mut attributes = libc::attrlist {
        bitmapcount: libc::ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: 0,
        volattr: libc::ATTR_VOL_CAPABILITIES,
        dirattr: 0,
        fileattr: 0,
        forkattr: 0,
    };
    let mut response = MaybeUninit::<Response>::zeroed();
    // SAFETY: The descriptor is live and both buffers match the supplied query.
    let result = unsafe {
        libc::fgetattrlist(
            directory.as_raw_fd(),
            (&raw mut attributes).cast(),
            response.as_mut_ptr().cast(),
            size_of::<Response>(),
            0,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: The buffers were initialized and the query succeeded.
    let response = unsafe { response.assume_init() };
    if response.length as usize != size_of::<Response>() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "APFS returned an invalid volume capability response",
        ));
    }
    Ok(response.capabilities)
}

pub(super) fn sync_directory(directory: &File) -> io::Result<()> {
    sync_file(directory)
}

pub(super) fn sync_file(file: &File) -> io::Result<()> {
    // SAFETY: The descriptor is live and F_FULLFSYNC takes no further arguments.
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_FULLFSYNC) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub(super) fn open_anchor(path: &Path) -> Result<File, EntryError> {
    // Darwin rejects combining NOFOLLOW_ANY with NOFOLLOW.
    openat(
        CWD,
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW_ANY,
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
    #[cfg(test)]
    tests::before_child_open();
    let volume = local_apfs(parent)?;
    let parent_mount = mount_identity(parent, &volume)?;
    if before.st_dev as u64 != parent_mount.native_id {
        return Err(EntryError::Unsafe(UnsafeTreeEntry::MountBoundary));
    }
    if kind == OFlags::NONBLOCK {
        // Darwin blocks device opens on nodev mounts even after a regular file is substituted.
        require_nodev(&volume)?;
    }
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
    let volume = local_apfs(&file)?;
    if mount_identity(&file, &volume)? != parent_mount {
        return Err(EntryError::Unsafe(UnsafeTreeEntry::MountBoundary));
    }
    if kind == OFlags::NONBLOCK {
        require_nodev(&volume)?;
    }
    Ok(file)
}

/// Reads a regular claim's identity without opening its payload.
pub(super) fn inspect_regular_claim(
    parent: &File,
    name: &OsStr,
) -> Result<Option<EntryIdentity>, EntryError> {
    let metadata = match statat(parent, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(metadata) => metadata,
        Err(Errno::NOENT) => return Ok(None),
        Err(error) => return Err(open_error(error)),
    };
    if FileType::from_raw_mode(metadata.st_mode) != FileType::RegularFile {
        return Ok(None);
    }
    let parent_mount = verify_volume(parent)?;
    if metadata.st_dev as u64 != parent_mount.native_id {
        return Err(EntryError::Unsafe(UnsafeTreeEntry::MountBoundary));
    }
    if metadata.st_nlink != 1 {
        return Err(EntryError::Unsafe(UnsafeTreeEntry::MultipleLinks));
    }
    Ok(Some(EntryIdentity {
        id: (parent_mount.native_id, metadata.st_ino),
    }))
}

fn open_error(error: Errno) -> EntryError {
    if error == Errno::LOOP {
        return EntryError::Unsafe(UnsafeTreeEntry::LinkOrReparsePoint);
    }
    io::Error::from(error).into()
}

pub(super) fn verify_volume(file: &File) -> Result<MountIdentity, EntryError> {
    Ok(mount_identity(file, &local_apfs(file)?)?)
}

fn local_apfs(file: &File) -> io::Result<libc::statfs> {
    let mut volume = MaybeUninit::<libc::statfs>::zeroed();
    // SAFETY: The retained file and the output storage are valid throughout fstatfs.
    if unsafe { libc::fstatfs(file.as_raw_fd(), volume.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: Successful fstatfs initialized the volume structure.
    let volume = unsafe { volume.assume_init() };
    if volume.f_flags & libc::MNT_LOCAL as u32 == 0
        || native_string(&volume.f_fstypename) != "apfs"
        || volume.f_mntonname[0] != b'/' as libc::c_char
    {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "directory tree requires a verified local APFS mount",
        ));
    }
    Ok(volume)
}

fn mount_identity(file: &File, volume: &libc::statfs) -> io::Result<MountIdentity> {
    Ok(MountIdentity {
        native_id: file.metadata()?.dev(),
        mount_path: native_string(&volume.f_mntonname),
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
