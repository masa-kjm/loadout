use std::ffi::{OsStr, OsString};
use std::fs::{File, Metadata};
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use rustix::fs::{
    AtFlags, CWD, Dir, Mode, OFlags, ResolveFlags, StatxFlags, fgetxattr_query, flistxattr,
    flistxattr_query, fstatfs, openat, openat2, readlinkat, statx,
};
use rustix::io::Errno;

pub(super) use super::unix_mutation::{
    create_directory, create_file, delete_handle, publish_child, remove_child,
};
use super::{EntryError, MountIdentity, UnsafeTreeEntry};
use crate::filesystem::EntryIdentity;

const ANCHORED_LOOKUP: ResolveFlags = ResolveFlags::BENEATH
    .union(ResolveFlags::NO_SYMLINKS)
    .union(ResolveFlags::NO_XDEV);

pub(super) fn require_mutation_capability(directory: &File, write: bool) -> io::Result<()> {
    use rustix::fs::{Access, StatVfsMountFlags, accessat, fstatvfs};

    if write {
        if fstatvfs(directory)?
            .f_flag
            .contains(StatVfsMountFlags::RDONLY)
        {
            return Err(io::Error::new(
                io::ErrorKind::ReadOnlyFilesystem,
                "ext4 mount is read-only",
            ));
        }
        accessat(
            directory,
            ".",
            Access::WRITE_OK | Access::EXEC_OK,
            AtFlags::EACCESS,
        )?;
    }
    Ok(())
}

pub(super) fn sync_directory(directory: &File) -> io::Result<()> {
    directory.sync_all()
}

pub(super) fn open_anchor(path: &Path) -> Result<File, EntryError> {
    openat2(
        CWD,
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS,
    )
    .map(File::from)
    .map_err(open_error)
}

pub(super) fn open_child(parent: &File, name: &OsStr) -> Result<File, EntryError> {
    let checked = openat2(
        parent,
        name,
        OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
        ANCHORED_LOOKUP,
    )
    .map(File::from)
    .map_err(open_error)?;
    let kind = checked.metadata()?.file_type();
    if kind.is_symlink() {
        return Err(EntryError::Unsafe(UnsafeTreeEntry::LinkOrReparsePoint));
    }
    if !kind.is_dir() && !kind.is_file() {
        return Err(EntryError::Unsafe(UnsafeTreeEntry::SpecialEntry));
    }

    // Reopen the retained object through procfs so a substituted special file is never opened for data.
    let proc_fds = proc_entry("fd", OFlags::PATH | OFlags::DIRECTORY)?;
    let file = File::from(
        openat(
            &proc_fds,
            checked.as_raw_fd().to_string().as_str(),
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK,
            Mode::empty(),
        )
        .map_err(io::Error::from)?,
    );
    if EntryIdentity::from_file(&checked)? != EntryIdentity::from_file(&file)? {
        return Err(io::Error::other("retained entry identity changed while opening").into());
    }
    Ok(file)
}

fn proc_entry(name: &str, flags: OFlags) -> io::Result<File> {
    let procfs = openat(
        CWD,
        "/proc",
        OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    if fstatfs(&procfs)?.f_type as u64 != libc::PROC_SUPER_MAGIC as u64 {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "expected a procfs mount",
        ));
    }
    let process = readlinkat(&procfs, "self", Vec::new())?;
    let process = process
        .to_str()
        .ok()
        .filter(|pid| !pid.is_empty() && pid.bytes().all(|byte| byte.is_ascii_digit()))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid procfs process identity",
            )
        })?;
    let path = format!("{process}/{name}");
    Ok(File::from(openat2(
        &procfs,
        path.as_str(),
        flags | OFlags::CLOEXEC,
        Mode::empty(),
        ANCHORED_LOOKUP,
    )?))
}

fn open_error(error: Errno) -> EntryError {
    match error {
        Errno::XDEV => EntryError::Unsafe(UnsafeTreeEntry::MountBoundary),
        Errno::LOOP => EntryError::Unsafe(UnsafeTreeEntry::LinkOrReparsePoint),
        _ => io::Error::from(error).into(),
    }
}

pub(super) fn verify_volume(file: &File) -> Result<MountIdentity, EntryError> {
    let stat = statx(file, "", AtFlags::EMPTY_PATH, StatxFlags::MNT_ID).map_err(io::Error::from)?;
    if StatxFlags::from_bits_retain(stat.stx_mask).contains(StatxFlags::MNT_ID) {
        let mount_id = stat.stx_mnt_id.to_string();
        let device = format!("{}:{}", stat.stx_dev_major, stat.stx_dev_minor);
        let mut mountinfo = String::new();
        proc_entry("mountinfo", OFlags::RDONLY)?.read_to_string(&mut mountinfo)?;
        if mountinfo
            .lines()
            .any(|line| supported_mount(line, &mount_id, &device))
        {
            return Ok(MountIdentity {
                native_id: stat.stx_mnt_id,
            });
        }
    }
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "directory tree requires a verified ext4 mount with user xattrs visible",
    )
    .into())
}

fn supported_mount(entry: &str, id: &str, device: &str) -> bool {
    let Some((mount, filesystem)) = entry.split_once(" - ") else {
        return false;
    };
    let mut fields = mount.split_whitespace();
    if fields.next() != Some(id) || fields.nth(1) != Some(device) {
        return false;
    }
    let mut filesystem = filesystem.split_whitespace();
    filesystem.next() == Some("ext4")
        && filesystem
            .nth(1)
            .is_some_and(|options| !options.split(',').any(|option| option == "nouser_xattr"))
}

pub(super) fn link_count(_: &File, metadata: &Metadata) -> io::Result<u64> {
    Ok(metadata.nlink())
}

pub(super) fn names(file: &File) -> Result<Vec<OsString>, EntryError> {
    const FS_CASEFOLD_FL: libc::c_long = 0x4000_0000;
    let mut flags: libc::c_long = 0;
    // SAFETY: The descriptor is live and the output is valid for FS_IOC_GETFLAGS.
    if unsafe { libc::ioctl(file.as_raw_fd(), libc::FS_IOC_GETFLAGS, &mut flags) } < 0 {
        return Err(io::Error::last_os_error().into());
    }
    if flags & FS_CASEFOLD_FL != 0 {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "ext4 casefold naming is unverified",
        )
        .into());
    }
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
    // Ext4 can suppress user attributes even when the on-disk mount default is omitted from mountinfo.
    match fgetxattr_query(file, "user.loadout.directory-copy-payload-check") {
        Err(Errno::NODATA) => {}
        Ok(_) => return Err(EntryError::Unsafe(UnsafeTreeEntry::ExtraPayload)),
        Err(error) => return Err(io::Error::from(error).into()),
    }
    let mut names = vec![0; flistxattr_query(file).map_err(io::Error::from)?];
    if names.is_empty() {
        return Ok(());
    }
    let length = flistxattr(file, names.as_mut_slice()).map_err(io::Error::from)?;
    for name in names[..length]
        .split(|byte| *byte == 0)
        .filter(|name| !name.is_empty())
    {
        if !excluded_attribute(name) {
            return Err(EntryError::Unsafe(UnsafeTreeEntry::ExtraPayload));
        }
    }
    Ok(())
}

fn excluded_attribute(name: &[u8]) -> bool {
    name.starts_with(b"trusted.")
        || matches!(
            name,
            b"system.posix_acl_access"
                | b"system.posix_acl_default"
                | b"security.selinux"
                | b"security.SMACK64"
                | b"security.capability"
        )
}

#[cfg(test)]
mod tests {
    use super::{
        CWD, Errno, File, Mode, OFlags, excluded_attribute, openat, require_primary_payload,
        supported_mount,
    };
    use crate::inspection::directory_copy::{TreeObservation, at};

    #[test]
    fn directory_copy_ext4_requires_user_payload_visibility_on_matching_mount() {
        let enabled = "42 1 8:1 / /fixture rw - ext4 /dev/sda rw,data=ordered";
        let disabled = "42 1 8:1 / /fixture rw - ext4 /dev/sda rw,nouser_xattr,data=ordered";
        assert!(supported_mount(enabled, "42", "8:1"));
        assert!(!supported_mount(disabled, "42", "8:1"));
        assert!(!supported_mount(enabled, "43", "8:1"));
        assert!(!supported_mount(enabled, "42", "8:2"));
        assert!(!supported_mount(
            &enabled.replace("ext4", "ext3"),
            "42",
            "8:1"
        ));
    }

    #[test]
    fn linux_attribute_policy_distinguishes_admin_and_kernel_metadata_from_payload() {
        assert!(excluded_attribute(b"trusted.opaque"));
        assert!(excluded_attribute(b"system.posix_acl_access"));
        assert!(!excluded_attribute(b"user.opaque"));
        assert!(!excluded_attribute(b"security.unknown"));
    }

    #[test]
    fn linux_attribute_probe_error_makes_observation_unavailable() {
        let path = std::env::temp_dir();
        let path_only =
            File::from(openat(CWD, &path, OFlags::PATH | OFlags::CLOEXEC, Mode::empty()).unwrap());
        let error = require_primary_payload(&path_only).unwrap_err();
        assert!(matches!(
            at(&path, error),
            TreeObservation::Unavailable { path: failed, source }
                if failed == path && source.raw_os_error() == Some(Errno::BADF.raw_os_error())
        ));
    }
}
