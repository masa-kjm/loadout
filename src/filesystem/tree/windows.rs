use std::ffi::{OsStr, OsString};
use std::fs::{File, Metadata};
use std::io;
use std::mem::{offset_of, size_of_val};
use std::os::windows::ffi::OsStringExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::ptr;

use windows_sys::Wdk::Storage::FileSystem::{
    FileFsDeviceInformation, NtFlushBuffersFileEx, NtQueryEaFile, NtQueryVolumeInformationFile,
};
use windows_sys::Win32::Foundation::{
    ERROR_HANDLE_EOF, ERROR_NO_MORE_FILES, HANDLE, RtlNtStatusToDosError, STATUS_BUFFER_OVERFLOW,
    STATUS_NO_EAS_ON_FILE, STATUS_NO_MORE_EAS, STATUS_SUCCESS,
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_CASE_SENSITIVE_INFO, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_FULL_DIR_INFO, FILE_INFO_BY_HANDLE_CLASS, FILE_STREAM_INFO,
    FileCaseSensitiveInfo, FileFullDirectoryInfo, FileFullDirectoryRestartInfo, FileStreamInfo,
    GetFileInformationByHandle, GetFileInformationByHandleEx, GetVolumeInformationByHandleW,
};
use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

use super::{EntryError, MountIdentity, UnsafeTreeEntry};
use crate::filesystem::windows as native;

pub(super) fn open_anchor(path: &Path) -> Result<File, EntryError> {
    Ok(File::options()
        .read(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?)
}

pub(super) fn open_writable_anchor(path: &Path) -> Result<File, EntryError> {
    Ok(File::options()
        .read(true)
        .write(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(|error| context("open NTFS directory with flush access", error))?)
}

pub(super) fn open_child(parent: &File, name: &OsStr) -> Result<File, EntryError> {
    Ok(native::open_tree_child(parent, name)?)
}

pub(super) fn verify_volume(file: &File) -> Result<MountIdentity, EntryError> {
    const FILE_REMOTE_DEVICE: u32 = 0x10;
    const FILE_DEVICE_DISK: u32 = 7;
    const FILE_DEVICE_DISK_FILE_SYSTEM: u32 = 8;
    const REQUIRED_NTFS_FLAGS: u32 = 0x0084_0080 | 0x0040_0000;
    let mut device = [0_u32; 2];
    let mut status = IO_STATUS_BLOCK::default();
    // SAFETY: The handle and output buffers remain valid for the synchronous volume query.
    let result = unsafe {
        NtQueryVolumeInformationFile(
            file.as_raw_handle() as HANDLE,
            &mut status,
            device.as_mut_ptr().cast(),
            size_of_val(&device) as u32,
            FileFsDeviceInformation,
        )
    };
    if result < 0 {
        return Err(context("NTFS device information", nt_error(result)).into());
    }
    let (kind, flags) = volume_flags(file)?;
    let name = kind.split(|unit| *unit == 0).next().unwrap_or_default();
    if matches!(device[0], FILE_DEVICE_DISK | FILE_DEVICE_DISK_FILE_SYSTEM)
        && device[1] & FILE_REMOTE_DEVICE == 0
        && name == [b'N' as u16, b'T' as u16, b'F' as u16, b'S' as u16]
        && flags & REQUIRED_NTFS_FLAGS == REQUIRED_NTFS_FLAGS
    {
        return Ok(MountIdentity {
            native_id: u64::from(device[0]),
        });
    }
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "directory tree requires a verified local NTFS volume",
    )
    .into())
}

fn volume_flags(file: &File) -> io::Result<([u16; 32], u32)> {
    let mut kind = [0_u16; 32];
    let mut flags = 0;
    // SAFETY: The handle and output buffers remain valid for the synchronous volume query.
    let success = unsafe {
        GetVolumeInformationByHandleW(
            file.as_raw_handle() as HANDLE,
            ptr::null_mut(),
            0,
            ptr::null_mut(),
            ptr::null_mut(),
            &mut flags,
            kind.as_mut_ptr(),
            kind.len() as u32,
        )
    };
    if success == 0 {
        return Err(context(
            "NTFS volume information",
            io::Error::last_os_error(),
        ));
    }
    Ok((kind, flags))
}

fn context(operation: &str, error: io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("{operation}: {error}"))
}

pub(super) fn require_mutation_capability(directory: &File, _: bool) -> io::Result<()> {
    const FILE_READ_ONLY_VOLUME: u32 = 0x0008_0000;
    if volume_flags(directory)?.1 & FILE_READ_ONLY_VOLUME != 0 {
        return Err(io::Error::new(
            io::ErrorKind::ReadOnlyFilesystem,
            "NTFS volume is read-only",
        ));
    }
    Ok(())
}

pub(super) fn create_directory(parent: &File, name: &OsStr) -> Result<File, EntryError> {
    Ok(native::create_relative_directory_no_replace(parent, name)?)
}

pub(super) fn create_file(parent: &File, name: &OsStr) -> Result<File, EntryError> {
    Ok(native::create_relative_file_no_replace(parent, name)?)
}

pub(super) fn delete_handle(
    parent: &File,
    name: &OsStr,
    directory: bool,
) -> io::Result<Option<File>> {
    if directory {
        native::open_relative_directory_for_delete(parent, name).map(Some)
    } else {
        native::open_relative_file_for_delete(parent, name).map(Some)
    }
}

pub(super) fn remove_child(_: &File, _: &OsStr, entry: &File, _: bool) -> io::Result<()> {
    native::mark_file_for_deletion_on_close(entry)
}

pub(super) fn publish_child(
    parent: &File,
    _: &OsStr,
    entry: &File,
    name: &OsStr,
) -> io::Result<()> {
    native::rename_relative_from_handle(entry, parent, name, false)
}

pub(super) fn sync_directory(directory: &File) -> io::Result<()> {
    let mut status = IO_STATUS_BLOCK::default();
    // SAFETY: The handle and result buffer remain live for the normal, synchronous flush.
    let result = unsafe {
        NtFlushBuffersFileEx(
            directory.as_raw_handle() as HANDLE,
            0,
            ptr::null(),
            0,
            &mut status,
        )
    };
    if result < 0 {
        Err(context("flush NTFS directory", nt_error(result)))
    } else {
        Ok(())
    }
}

pub(super) fn link_count(file: &File, _: &Metadata) -> io::Result<u64> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: The handle remains live and info is a writable result for this call.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle() as HANDLE, &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(u64::from(info.nNumberOfLinks))
}

pub(super) fn names(file: &File) -> Result<Vec<OsString>, EntryError> {
    let mut case = FILE_CASE_SENSITIVE_INFO::default();
    // SAFETY: The handle remains live and case is writable for the supplied information class.
    if unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle() as HANDLE,
            FileCaseSensitiveInfo,
            (&mut case as *mut FILE_CASE_SENSITIVE_INFO).cast(),
            size_of_val(&case) as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error().into());
    }
    if case.Flags != 0 {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "NTFS case-sensitive naming is unverified",
        )
        .into());
    }

    let mut query = FileFullDirectoryRestartInfo;
    let mut names = Vec::new();
    let mut buffer = QueryBuffer::new();
    loop {
        let bytes = match buffer.query(file, query) {
            Ok(bytes) => bytes,
            Err(error) if error.raw_os_error() == Some(ERROR_NO_MORE_FILES as i32) => {
                return Ok(names);
            }
            Err(error) => return Err(error.into()),
        };
        let mut offset = 0;
        loop {
            let (name, next) = name_record(
                bytes,
                offset,
                offset_of!(FILE_FULL_DIR_INFO, FileNameLength),
                offset_of!(FILE_FULL_DIR_INFO, FileName),
            )?;
            if name != "." && name != ".." {
                names.push(name);
            }
            let Some(next) = next else { break };
            offset = next;
        }
        query = FileFullDirectoryInfo;
    }
}

pub(super) fn require_primary_payload(file: &File) -> Result<(), EntryError> {
    let mut buffer = QueryBuffer::new();
    match buffer.query(file, FileStreamInfo) {
        Ok(bytes) => {
            let mut offset = 0;
            loop {
                let (name, next) = name_record(
                    bytes,
                    offset,
                    offset_of!(FILE_STREAM_INFO, StreamNameLength),
                    offset_of!(FILE_STREAM_INFO, StreamName),
                )?;
                if name != "::$DATA" && !name.is_empty() {
                    return Err(EntryError::Unsafe(UnsafeTreeEntry::ExtraPayload));
                }
                let Some(next) = next else { break };
                offset = next;
            }
        }
        Err(error) if error.raw_os_error() == Some(ERROR_HANDLE_EOF as i32) => {}
        Err(error) => return Err(error.into()),
    }

    let mut restart = true;
    loop {
        let mut status = IO_STATUS_BLOCK::default();
        // SAFETY: The handle and aligned result buffer stay valid throughout the synchronous query.
        let result = unsafe {
            NtQueryEaFile(
                file.as_raw_handle() as HANDLE,
                &mut status,
                buffer.0.as_mut_ptr().cast(),
                size_of_val(buffer.0.as_slice()) as u32,
                false,
                ptr::null(),
                0,
                ptr::null(),
                restart,
            )
        };
        match result {
            STATUS_NO_EAS_ON_FILE | STATUS_NO_MORE_EAS if restart => return Ok(()),
            STATUS_SUCCESS | STATUS_BUFFER_OVERFLOW => {
                let bytes = buffer
                    .bytes()
                    .get(..status.Information)
                    .ok_or_else(invalid_ea)?;
                require_kernel_eas(bytes)?;
                if result == STATUS_SUCCESS {
                    return Ok(());
                }
                // An overflowing query returns complete records and advances the handle's cursor.
                restart = false;
            }
            result => {
                return Err(context("query NTFS extended attributes", nt_error(result)).into());
            }
        }
    }
}

fn invalid_ea() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid NTFS extended attribute record",
    )
}

fn require_kernel_eas(mut bytes: &[u8]) -> Result<(), EntryError> {
    const KERNEL_PREFIX: &[u8] = b"$Kernel.";
    loop {
        // FILE_FULL_EA_INFORMATION starts with a fixed eight-byte header.
        let &[a, b, c, d, flags, name_len, lo, hi] =
            bytes.first_chunk::<8>().ok_or_else(invalid_ea)?;
        let next = u32::from_le_bytes([a, b, c, d]) as usize;
        let name_end = 8 + usize::from(name_len);
        let end = name_end + 1 + usize::from(u16::from_le_bytes([lo, hi]));
        let padded_end = end.next_multiple_of(4);
        if !matches!(flags, 0 | 0x80)
            || name_len == 0
            || end > bytes.len()
            || bytes[name_end] != 0
            || (next == 0 && bytes.len() > padded_end)
            || (next != 0 && (next != padded_end || next >= bytes.len()))
        {
            return Err(invalid_ea().into());
        }
        let name = &bytes[8..name_end];
        if name
            .iter()
            .any(|byte| byte.is_ascii_control() || b"\\/:*?\"<>|,+=[];".contains(byte))
        {
            return Err(invalid_ea().into());
        }
        // NTFS reserves the $Kernel. namespace for EAs set by kernel-mode components.
        if name.len() <= KERNEL_PREFIX.len()
            || !name[..KERNEL_PREFIX.len()].eq_ignore_ascii_case(KERNEL_PREFIX)
        {
            return Err(EntryError::Unsafe(UnsafeTreeEntry::ExtraPayload));
        }
        if !name.is_ascii() {
            return Err(invalid_ea().into());
        }
        if next == 0 {
            return Ok(());
        }
        bytes = &bytes[next..];
    }
}

struct QueryBuffer(Vec<u64>);

impl QueryBuffer {
    fn new() -> Self {
        Self(vec![0; 8192])
    }

    fn query(&mut self, file: &File, class: FILE_INFO_BY_HANDLE_CLASS) -> io::Result<&[u8]> {
        self.0.fill(0);
        let length = size_of_val(self.0.as_slice());
        // SAFETY: The handle and aligned output buffer are valid and large enough for length bytes.
        if unsafe {
            GetFileInformationByHandleEx(
                file.as_raw_handle() as HANDLE,
                class,
                self.0.as_mut_ptr().cast(),
                length as u32,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(self.bytes())
    }

    fn bytes(&self) -> &[u8] {
        // SAFETY: The fully initialized buffer owns these bytes and the slice borrows it.
        unsafe {
            std::slice::from_raw_parts(self.0.as_ptr().cast(), size_of_val(self.0.as_slice()))
        }
    }
}

fn name_record(
    bytes: &[u8],
    offset: usize,
    length_at: usize,
    name_at: usize,
) -> io::Result<(OsString, Option<usize>)> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid NTFS name query record");
    let word = |at| {
        bytes
            .get(at..at + 4)
            .and_then(|word| word.try_into().ok())
            .map(u32::from_le_bytes)
            .map(|word| word as usize)
            .ok_or_else(invalid)
    };
    let stride = word(offset)?;
    let length = word(offset + length_at)?;
    let name_start = offset + name_at;
    let name_end = name_start.checked_add(length).ok_or_else(invalid)?;
    if length % 2 != 0
        || stride != 0 && (offset + stride < name_end || offset + stride >= bytes.len())
    {
        return Err(invalid());
    }
    let name = bytes.get(name_start..name_end).ok_or_else(invalid)?;
    let (pairs, _) = name.as_chunks::<2>();
    let wide = pairs
        .iter()
        .copied()
        .map(u16::from_le_bytes)
        .collect::<Vec<_>>();
    Ok((
        OsString::from_wide(&wide),
        (stride != 0).then_some(offset + stride),
    ))
}

fn nt_error(status: i32) -> io::Error {
    // SAFETY: This converts the numeric NTSTATUS returned by the preceding system call.
    io::Error::from_raw_os_error(unsafe { RtlNtStatusToDosError(status) } as i32)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ea_record(name: &[u8]) -> Vec<u8> {
        let mut bytes = vec![0, 0, 0, 0, 0, name.len() as u8, 1, 0];
        bytes.extend_from_slice(name);
        bytes.extend_from_slice(&[0, 42]);
        bytes
    }

    fn ea_pair(first: &[u8], second: &[u8]) -> Vec<u8> {
        let mut bytes = ea_record(first);
        let next = bytes.len().next_multiple_of(4);
        bytes.resize(next, 0);
        bytes[..4].copy_from_slice(&(next as u32).to_le_bytes());
        bytes.extend(ea_record(second));
        bytes
    }

    #[test]
    fn ntfs_extended_attributes_accept_kernel_metadata_only() {
        require_kernel_eas(&ea_pair(
            b"$KERNEL.PURGE.CS00A0000",
            b"$Kernel.Purge.Sec.FileHash",
        ))
        .unwrap();
    }

    #[test]
    fn ntfs_extended_attributes_reject_user_payload_anywhere_in_the_list() {
        let kernel = b"$KERNEL.PURGE.SEC.FILEHASH";
        let user = b"$KERNEL-LIKE.USER";
        for bytes in [
            ea_record(user),
            ea_pair(kernel, user),
            ea_pair(user, kernel),
        ] {
            assert!(matches!(
                require_kernel_eas(&bytes),
                Err(EntryError::Unsafe(UnsafeTreeEntry::ExtraPayload))
            ));
        }
    }

    #[test]
    fn ntfs_extended_attributes_reject_incomplete_and_malformed_records() {
        let kernel = b"$KERNEL.PURGE.SEC.FILEHASH";
        let mut invalid_offset = ea_pair(kernel, kernel);
        invalid_offset[0] = 4;
        let mut hidden_trailing_entry = ea_pair(kernel, kernel);
        hidden_trailing_entry[..4].fill(0);
        let mut truncated = ea_pair(kernel, kernel);
        truncated.pop();
        let mut unterminated = ea_record(kernel);
        unterminated[8 + kernel.len()] = 1;
        for bytes in [
            vec![],
            invalid_offset,
            hidden_trailing_entry,
            truncated,
            unterminated,
            ea_record(b"$KERNEL.bad\0name"),
        ] {
            assert!(matches!(
                require_kernel_eas(&bytes),
                Err(EntryError::Io(error)) if error.kind() == io::ErrorKind::InvalidData
            ));
        }
    }
}
