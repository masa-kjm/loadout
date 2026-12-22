//! Makes new Unix state-directory entries durable before the repository grants write access.

use super::*;
use crate::filesystem::EntryIdentity;

const PENDING: &str = ".loadout-state-directory-pending";
const RECORD: &[u8] = b"loadout.state-directory-pending.v1\n";

pub(super) fn ensure_durable(directory: &Path) -> Result<(), StateRepositoryError> {
    let directory_io = |source| StateRepositoryError::StateDirectoryIo {
        path: directory.to_owned(),
        source,
    };
    if let Some(parent) = directory.parent() {
        ensure_durable(parent)?;
    }
    match fs::metadata(directory) {
        Ok(metadata) if metadata.is_dir() => (),
        Ok(_) => {
            return Err(StateRepositoryError::StateDirectoryNotDirectory {
                path: directory.to_owned(),
            });
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            create_pending(directory).map_err(directory_io)?;
        }
        Err(error) => return Err(directory_io(error)),
    }
    finish_pending(directory)
}

fn create_pending(destination: &Path) -> io::Result<()> {
    let parent = destination
        .parent()
        .ok_or_else(|| io::Error::other("state directory parent is absent"))?;
    for _ in 0..MAX_TEMPORARY_NAME_ATTEMPTS {
        let nonce = NEXT_TEMPORARY_NONCE.fetch_add(1, Ordering::Relaxed);
        let staging = parent.join(format!(
            ".loadout-state-directory-{}-{nonce}.tmp",
            std::process::id()
        ));
        match fs::create_dir(&staging) {
            Ok(()) => return publish_pending(&staging, destination),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::other(
        "cannot allocate a temporary state directory",
    ))
}

fn publish_pending(staging: &Path, destination: &Path) -> io::Result<()> {
    let staging_identity = EntryIdentity::from_path(staging)?;
    let marker = staging.join(PENDING);
    let mut marker_identity = None;
    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&marker)?;
        marker_identity = Some(EntryIdentity::from_file(&file)?);
        file.write_all(RECORD)?;
        file.sync_all()?;
        flush_state_directory(staging)?;
        if !staging_identity.matches_path(staging) {
            return Err(io::Error::other(
                "temporary state directory identity changed",
            ));
        }
        // The marker becomes visible at the same time as the directory entry.
        rename_new_directory(staging, destination)
    })();
    if result.is_err() && staging_identity.matches_path(staging) {
        if marker_identity.is_some_and(|identity| identity.matches_path(&marker)) {
            let _ = fs::remove_file(&marker);
        }
        let _ = fs::remove_dir(staging);
    }
    match result {
        Err(error)
            if error.kind() == io::ErrorKind::AlreadyExists
                && fs::metadata(destination)?.is_dir() =>
        {
            Ok(())
        }
        result => result,
    }
}

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
fn rename_new_directory(staging: &Path, destination: &Path) -> io::Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    renameat_with(CWD, staging, CWD, destination, RenameFlags::NOREPLACE).map_err(Into::into)
}

#[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
fn rename_new_directory(_: &Path, _: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "atomic state directory creation is unavailable",
    ))
}

fn finish_pending(directory: &Path) -> Result<(), StateRepositoryError> {
    let marker = directory.join(PENDING);
    let marker_error = |source| StateRepositoryError::StateDirectoryIo {
        path: marker.clone(),
        source,
    };
    // A missing marker only requires search permission on the existing directory.
    let identity = match EntryIdentity::from_path(&marker) {
        Ok(identity) => identity,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(source) => return Err(marker_error(source)),
    };
    let record = match read_task_plain_file(&marker) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(source) => return Err(marker_error(source)),
    };
    if record != RECORD {
        return Err(StateRepositoryError::StateDirectoryIo {
            path: marker,
            source: io::Error::other("invalid pending state directory marker"),
        });
    }
    let physical_directory =
        directory
            .canonicalize()
            .map_err(|source| StateRepositoryError::StateDirectoryIo {
                path: directory.to_owned(),
                source,
            })?;
    let parent =
        physical_directory
            .parent()
            .ok_or_else(|| StateRepositoryError::StateDirectoryIo {
                path: physical_directory.clone(),
                source: io::Error::other("pending state directory has no parent"),
            })?;
    let flush = || {
        #[cfg(test)]
        migration_publication_boundary(MigrationPublicationFault::StateDirectoryParentFlush)?;
        flush_state_directory(parent)
    };
    flush().map_err(|source| CommitError::StateDirectoryAncestorFlush {
        path: parent.to_owned(),
        source,
    })?;
    let physical_marker = physical_directory.join(PENDING);
    match EntryIdentity::from_path(&physical_marker) {
        Ok(current) if current == identity => (),
        Ok(_) => {
            return Err(marker_error(io::Error::other(
                "pending state directory marker identity changed",
            )));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(source) => return Err(marker_error(source)),
    }
    match fs::remove_file(&physical_marker) {
        Ok(()) => flush_state_directory(&physical_directory).map_err(marker_error),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(marker_error(source)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interrupted_publication_is_rechecked_on_retry() {
        const TEST: &str = "state::repository::state_directory::tests::interrupted_publication_is_rechecked_on_retry";
        const CHILD_DIRECTORY: &str = "LOADOUT_ADOPTION_DIRECTORY_INTERRUPTION_TEST";
        const INTERRUPTED: i32 = 37;

        if let Some(path) = std::env::var_os(CHILD_DIRECTORY) {
            let pending = PathBuf::from(path);
            ensure_durable(pending.parent().unwrap()).unwrap();
            create_pending(&pending).unwrap();
            // Stop between publishing the new entry and flushing its parent.
            std::process::exit(INTERRUPTED);
        }

        let root = std::env::temp_dir().join(format!(
            "loadout-state-directory-interruption-{}-{}",
            std::process::id(),
            NEXT_TEMPORARY_NONCE.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        struct Fixture(PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let fixture = Fixture(root.canonicalize().unwrap());
        let pending_directory = fixture.0.join("fresh/nested");
        let directory = pending_directory.join("state");
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST])
            .env(CHILD_DIRECTORY, &pending_directory)
            .output()
            .unwrap();
        assert_eq!(child.status.code(), Some(INTERRUPTED), "{child:?}");
        assert_eq!(fs::read(pending_directory.join(PENDING)).unwrap(), RECORD);
        assert!(!directory.exists());

        let repository = StateRepository::new(ResolvedPath::new(directory.clone()).unwrap());
        type BeginWrite = fn(&StateRepository) -> Result<(), StateRepositoryError>;
        let begin_writes: [BeginWrite; 3] = [
            |repository| repository.acquire_exclusive().map(drop),
            |repository| repository.acquire_exclusive_for_task().map(drop),
            |repository| repository.acquire_exclusive_for_migration().map(drop),
        ];
        for begin_write in begin_writes {
            let _fault = fail_migration_publication_at_for_test(
                MigrationPublicationFault::StateDirectoryParentFlush,
            );
            assert!(matches!(
                begin_write(&repository),
                Err(StateRepositoryError::Commit(CommitError::StateDirectoryAncestorFlush { path, .. }))
                    if path == fixture.0.join("fresh")
            ));
            assert!(!directory.exists());
        }
        let session = repository.acquire_exclusive_for_task().unwrap();
        session
            .publish_adoption_candidate(None, b"candidate", |_| Ok(()))
            .unwrap();
        assert!(!pending_directory.join(PENDING).exists());
        assert_eq!(
            fs::read(directory.join(STATE_FILE_NAME)).unwrap(),
            b"candidate"
        );
    }
}
