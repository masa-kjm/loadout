//! Runtime publication coordination for cooperating Loadout processes.

use std::{
    fs::{self, OpenOptions},
    io::{self, Read},
    path::{Path, PathBuf},
};

use super::{EntryIdentity, is_link_or_reparse_point};

const PUBLICATION_MARKER: &str = ".loadout-runtime-publication";
const PENDING_PUBLICATION: &str = ".loadout-runtime-publication-pending";

fn busy() -> io::Error {
    io::Error::new(
        io::ErrorKind::WouldBlock,
        format!(
            "runtime publication is in progress or unresolved ({PUBLICATION_MARKER} or {PENDING_PUBLICATION})"
        ),
    )
}

fn ensure_no_publication(path: &Path) -> io::Result<()> {
    ensure_marker_absent(&path.with_file_name(PUBLICATION_MARKER))?;
    ensure_marker_absent(&path.with_file_name(PENDING_PUBLICATION))
}

fn ensure_marker_absent(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(_) => Err(busy()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn plain_runtime_exists(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() && !is_link_or_reparse_point(&metadata) => Ok(true),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid runtime file",
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// Reads a document that has finished publication without taking a writing lock.
pub(crate) fn read(path: &Path) -> io::Result<Option<String>> {
    ensure_no_publication(path)?;
    if !plain_runtime_exists(path)? {
        ensure_no_publication(path)?;
        if plain_runtime_exists(path)? {
            return Err(io::Error::other(
                "runtime configuration appeared during read",
            ));
        }
        return Ok(None);
    }

    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let mut file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || is_link_or_reparse_point(&metadata) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid runtime file",
        ));
    }
    let identity = EntryIdentity::from_file(&file)?;
    let mut document = String::new();
    file.read_to_string(&mut document)?;
    ensure_no_publication(path)?;
    // A publisher can start and roll back between the marker checks.
    // Keep the opened file alive so its identity cannot be reused before this check.
    if !identity.matches_path(path) {
        return Err(io::Error::other(
            "runtime configuration changed during read",
        ));
    }
    drop(file);
    Ok(Some(document))
}

/// Reads the runtime selection while preserving support for a linked configuration file.
pub(crate) fn read_selection(path: &Path) -> io::Result<Option<String>> {
    ensure_no_publication(path)?;
    if !fs::symlink_metadata(path).is_ok_and(|metadata| is_link_or_reparse_point(&metadata)) {
        return read(path);
    }
    let target = fs::canonicalize(path)?;
    let document = read(&target)?.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "runtime configuration link target is absent",
        )
    })?;
    ensure_no_publication(path)?;
    if fs::canonicalize(path)? != target {
        return Err(io::Error::other(
            "runtime configuration link changed during read",
        ));
    }
    Ok(Some(document))
}

#[cfg(unix)]
struct ParentLock(fs::File);

#[cfg(unix)]
impl ParentLock {
    fn acquire(parent: &Path) -> io::Result<Self> {
        use std::{fs::TryLockError, os::unix::fs::OpenOptionsExt};

        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY)
            .open(parent)?;
        file.try_lock().map_err(|error| match error {
            TryLockError::WouldBlock => busy(),
            TryLockError::Error(error) => error,
        })?;
        let lock = Self(file);
        if EntryIdentity::from_file(&lock.0)?
            != EntryIdentity::from_metadata(&fs::metadata(parent)?)?
        {
            return Err(io::Error::other(
                "runtime parent changed while acquiring its lock",
            ));
        }
        Ok(lock)
    }
}

#[cfg(unix)]
impl Drop for ParentLock {
    fn drop(&mut self) {
        // A child forked before cleanup may still hold a descriptor for this open file description.
        let _ = self.0.unlock();
    }
}

/// Keeps a persistent guard until removal of the publication marker has been synchronized.
pub(crate) struct Publication {
    parent: PathBuf,
    parent_identity: EntryIdentity,
    marker: PathBuf,
    marker_identity: EntryIdentity,
    pending: Option<(PathBuf, EntryIdentity)>,
    marker_removed: bool,
    retained: bool,
    #[cfg(unix)]
    locked_parent: ParentLock,
}

impl Publication {
    pub(crate) fn begin(path: &Path) -> io::Result<Self> {
        let parent = path
            .parent()
            .ok_or_else(|| io::Error::other("runtime path has no parent"))?;
        #[cfg(unix)]
        let locked_parent = ParentLock::acquire(parent)?;
        #[cfg(unix)]
        let parent_identity = EntryIdentity::from_file(&locked_parent.0)?;
        #[cfg(not(unix))]
        let parent_identity = EntryIdentity::from_path(parent)?;
        let marker = path.with_file_name(PUBLICATION_MARKER);
        let pending = path.with_file_name(PENDING_PUBLICATION);
        ensure_marker_absent(&pending)?;
        let file = create_marker(&marker)?;
        let mut publication = Self {
            parent: parent.to_owned(),
            parent_identity,
            marker,
            marker_identity: EntryIdentity::from_file(&file)?,
            pending: None,
            marker_removed: false,
            retained: false,
            #[cfg(unix)]
            locked_parent,
        };
        file.sync_all()?;
        let pending_file = create_marker(&pending)?;
        publication.pending = Some((pending, EntryIdentity::from_file(&pending_file)?));
        pending_file.sync_all()?;
        Ok(publication)
    }

    pub(crate) fn verify(&self) -> io::Result<()> {
        if self.parent_identity.matches_path(&self.parent)
            && self.marker_identity.matches_path(&self.marker)
            && self
                .pending
                .as_ref()
                .is_some_and(|(path, identity)| identity.matches_path(path))
        {
            Ok(())
        } else {
            Err(io::Error::other(
                "runtime publication marker or parent changed",
            ))
        }
    }

    pub(crate) fn sync_parent(&self) -> io::Result<()> {
        #[cfg(unix)]
        {
            if !self.parent_identity.matches_path(&self.parent) {
                return Err(io::Error::other("runtime parent changed"));
            }
            self.locked_parent.0.sync_all()?;
        }
        Ok(())
    }

    pub(crate) fn remove_marker(&mut self) -> io::Result<()> {
        if !self.parent_identity.matches_path(&self.parent)
            || !self.marker_identity.matches_path(&self.marker)
        {
            return Err(io::Error::other(
                "runtime publication marker or parent changed",
            ));
        }
        #[cfg(all(test, unix))]
        if MARKER_REMOVAL_FAILURES.with(|fault| {
            let remaining = fault.get();
            fault.set(remaining.saturating_sub(1));
            remaining != 0
        }) {
            return Err(io::Error::from_raw_os_error(libc::EIO));
        }
        fs::remove_file(&self.marker)?;
        self.marker_removed = true;
        Ok(())
    }

    pub(crate) fn release_pending(&mut self) -> io::Result<()> {
        let Some((path, identity)) = &self.pending else {
            return Ok(());
        };
        if !self.marker_removed
            || !self.parent_identity.matches_path(&self.parent)
            || !identity.matches_path(path)
        {
            return Err(io::Error::other(
                "runtime pending publication marker or parent changed",
            ));
        }
        ensure_marker_absent(&self.marker)?;
        fs::remove_file(path)?;
        self.pending = None;
        // The approval publication was already synchronized while the pending marker blocked access.
        // If this cleanup cannot be synchronized, a crash may leave the pending marker to recover.
        let _ = self.sync_parent();
        Ok(())
    }

    pub(crate) fn retain(&mut self) {
        self.retained = true;
    }
}

fn create_marker(path: &Path) -> io::Result<fs::File> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|error| {
            if error.kind() == io::ErrorKind::AlreadyExists {
                busy()
            } else {
                error
            }
        })
}

#[cfg(all(test, unix))]
thread_local! {
    static MARKER_REMOVAL_FAILURES: std::cell::Cell<u8> = const { std::cell::Cell::new(0) };
}

#[cfg(all(test, unix))]
pub(crate) fn fail_marker_removals_for_test(count: u8) {
    MARKER_REMOVAL_FAILURES.with(|fault| assert_eq!(fault.replace(count), 0));
}

impl Drop for Publication {
    fn drop(&mut self) {
        if !self.retained && (self.marker_removed || self.remove_marker().is_ok()) {
            let _ = self.release_pending();
        }
    }
}

#[cfg(all(test, unix))]
#[test]
fn publication_cleanup_unlocks_with_a_duplicate_descriptor_still_open() {
    let parent = std::env::temp_dir().join(format!("loadout-runtime-lock-{}", std::process::id()));
    fs::create_dir(&parent).unwrap();
    let destination = parent.join("loadout.yaml");

    let publication = Publication::begin(&destination).unwrap();
    // Like a descriptor inherited by fork, this duplicate shares the locked open file description.
    let duplicate = publication.locked_parent.0.try_clone().unwrap();
    assert_eq!(
        ParentLock::acquire(&parent).err().unwrap().kind(),
        io::ErrorKind::WouldBlock
    );
    drop(publication);
    ensure_no_publication(&destination).unwrap();
    let retry = Publication::begin(&destination);
    drop(duplicate);

    drop(retry.unwrap());
    fs::remove_dir(parent).unwrap();
}
