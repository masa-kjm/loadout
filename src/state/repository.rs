//! Strict state-file persistence, exclusive locking, and operation transitions.

use std::collections::BTreeSet;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::domain::hashes::{CanonicalHashError, DesiredHash};
use crate::domain::known::{KnownFileLink, KnownState, KnownStateError};
use crate::domain::paths::ResolvedPath;
use crate::domain::plan::{ActionKind, PlannedAction, PlannedActionGraph, PlannedResourceAction};
use crate::schema_generation::CURRENT_MANAGED_GENERATION;
pub(crate) use crate::state::codec::StateDecodeError;
use crate::state::codec::{StateDocument, decode_schema_version};
use crate::state::operation::{
    ActionId, ActionStatus, OperationId, OperationRecord, OperationRecordError, RecordedAction,
    RecordedKnownStateUpdate, SkipReason,
};

#[cfg(unix)]
mod state_directory;

const STATE_FILE_NAME: &str = "state.json";
const LOCK_FILE_NAME: &str = "state.lock";
const MAX_TEMPORARY_NAME_ATTEMPTS: u64 = 128;

static NEXT_OPERATION_NONCE: AtomicU64 = AtomicU64::new(0);
static NEXT_TEMPORARY_NONCE: AtomicU64 = AtomicU64::new(0);
static NEXT_REPLACEMENT_NONCE: AtomicU64 = AtomicU64::new(0);

#[cfg(test)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum MigrationPublicationFault {
    Replace,
    #[cfg(unix)]
    StateDirectoryParentFlush,
    TaskDirectoryFlush,
    PostPublicationValidation,
}

#[cfg(test)]
thread_local! {
    static MIGRATION_PUBLICATION_FAULT: std::cell::Cell<Option<(MigrationPublicationFault, usize)>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
pub(crate) struct MigrationPublicationFaultGuard;

#[cfg(test)]
pub(crate) fn fail_migration_publication_at_for_test(
    point: MigrationPublicationFault,
) -> MigrationPublicationFaultGuard {
    fail_migration_publication_after_for_test(point, 0)
}

#[cfg(test)]
pub(crate) fn fail_migration_publication_after_for_test(
    point: MigrationPublicationFault,
    skip: usize,
) -> MigrationPublicationFaultGuard {
    MIGRATION_PUBLICATION_FAULT.with(|slot| {
        assert!(
            slot.get().is_none(),
            "migration publication fault already installed"
        );
        slot.set(Some((point, skip)));
    });
    MigrationPublicationFaultGuard
}

#[cfg(test)]
impl Drop for MigrationPublicationFaultGuard {
    fn drop(&mut self) {
        MIGRATION_PUBLICATION_FAULT.with(|slot| slot.set(None));
    }
}

#[cfg(test)]
fn migration_publication_boundary(point: MigrationPublicationFault) -> io::Result<()> {
    MIGRATION_PUBLICATION_FAULT.with(|slot| {
        let Some((target, skip)) = slot.get() else {
            return Ok(());
        };
        if point != target {
            return Ok(());
        }
        if skip > 0 {
            slot.set(Some((target, skip - 1)));
            return Ok(());
        }
        slot.set(None);
        Err(io::Error::other(format!(
            "injected migration publication failure at {point:?}"
        )))
    })
}

/// A complete in-memory state snapshot validated against the v0.2.0 state schema.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct PersistedState {
    known: KnownState,
    task_known: std::collections::BTreeMap<
        crate::domain::ids::FullyQualifiedResourceId,
        crate::state::task_record::TaskKnownMember,
    >,
    active_operation: Option<OperationRecord>,
}

impl PersistedState {
    /// Accepts decoded facts only after checking applied topology, operation, and Known consistency.
    pub(super) fn from_parts(
        known: KnownState,
        active_operation: Option<OperationRecord>,
    ) -> Result<Self, StateDecodeError> {
        Self::from_parts_with_tasks(known, std::collections::BTreeMap::new(), active_operation)
    }

    pub(super) fn from_parts_with_tasks(
        known: KnownState,
        task_known: std::collections::BTreeMap<
            crate::domain::ids::FullyQualifiedResourceId,
            crate::state::task_record::TaskKnownMember,
        >,
        active_operation: Option<OperationRecord>,
    ) -> Result<Self, StateDecodeError> {
        let resource_ids = known
            .resources()
            .map(|resource| resource.resource_id())
            .chain(task_known.keys())
            .collect::<BTreeSet<_>>();
        let topology = known.topology();
        if topology
            .current_direct()
            .iter()
            .chain(topology.historical_direct())
            .any(|fact| !resource_ids.contains(&fact.from) || !resource_ids.contains(&fact.to))
            || topology
                .current_barriers()
                .iter()
                .chain(topology.historical_barriers())
                .flat_map(|fact| &fact.members)
                .any(|member| !resource_ids.contains(member))
        {
            return Err(StateDecodeError::InvalidTopology(
                "applied topology references an absent Known resource",
            ));
        }
        if let Some(operation) = &active_operation {
            operation
                .validate_loaded_direct_predecessors(&known)
                .map_err(StateDecodeError::InvalidOperation)?;
            operation
                .validate_loaded_topology(known.topology())
                .map_err(StateDecodeError::InvalidOperation)?;
            for (_, action) in operation.actions() {
                if let Some(temporary_path) = action.temporary_path()
                    && known
                        .resources()
                        .any(|resource| resource.target_path() == temporary_path)
                {
                    return Err(StateDecodeError::InvalidOperation(
                        OperationRecordError::DuplicateTargetPath {
                            target_path: temporary_path.clone(),
                        },
                    ));
                }
            }
            validate_succeeded_actions(&known, operation)?;
            validate_unfinished_stale_action_known_state(&known, operation)?;
        }
        Ok(Self {
            known,
            task_known,
            active_operation,
        })
    }

    fn empty() -> Self {
        Self::default()
    }

    /// Verified historical facts supplied to the planner.
    pub(crate) fn known(&self) -> &KnownState {
        &self.known
    }

    pub(crate) fn task_known(
        &self,
    ) -> &std::collections::BTreeMap<
        crate::domain::ids::FullyQualifiedResourceId,
        crate::state::task_record::TaskKnownMember,
    > {
        &self.task_known
    }

    /// A started operation whose result may need recovery, if any.
    pub(crate) fn active_operation(&self) -> Option<&OperationRecord> {
        self.active_operation.as_ref()
    }
}

/// Access point for one platform state directory.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct StateRepository {
    state_directory: ResolvedPath,
    #[cfg(test)]
    fail_state_write_preflight: bool,
}

impl StateRepository {
    /// Binds a repository to the resolved platform state directory without I/O.
    pub(crate) fn new(state_directory: ResolvedPath) -> Self {
        Self {
            state_directory,
            #[cfg(test)]
            fail_state_write_preflight: false,
        }
    }

    pub(crate) fn state_directory(&self) -> &ResolvedPath {
        &self.state_directory
    }

    /// Loads and validates state without creating a directory, lock, or state file.
    pub(crate) fn load(&self) -> Result<PersistedState, StateRepositoryError> {
        read_state_file(&self.state_file_path())
    }

    /// Reads a task state snapshot without taking a lock, preserving the task reader's no-follow and identity checks.
    pub(crate) fn read_task_source_unlocked(
        &self,
    ) -> Result<Option<Vec<u8>>, StateRepositoryError> {
        read_task_source_file(self.state_file_path())
    }

    /// Reads opaque bytes for the explicit migration preflight without creating a lock or state directory.
    ///
    /// Only the migration facade may interpret these bytes as a legacy document.
    pub(crate) fn read_source_for_migration(&self) -> Result<Vec<u8>, StateRepositoryError> {
        fs::read(self.state_file_path()).map_err(|source| StateRepositoryError::StateRead {
            path: self.state_file_path(),
            source,
        })
    }

    /// Creates the state directory and holds the exclusive operating-system lock.
    pub(crate) fn acquire_exclusive(&self) -> Result<LockedStateRepository, StateRepositoryError> {
        let MigrationLockedStateRepository { repository, _lock } = self.lock_for_state_write()?;
        let state = self.load()?;
        Ok(LockedStateRepository {
            repository,
            state,
            _lock,
            last_closed_operation: None,
            #[cfg(test)]
            next_commit_fault: None,
            #[cfg(test)]
            commits_before_fault: 0,
            #[cfg(test)]
            fail_state_write_preflight: self.fail_state_write_preflight,
        })
    }

    /// Acquires only the state lock for an explicit migration operation.
    ///
    /// Unlike normal acquisition, this deliberately does not decode the state file.
    /// The migration module supplies the sole schema-3 reader and must validate a schema-4 candidate before this session publishes it.
    pub(crate) fn acquire_exclusive_for_migration(
        &self,
    ) -> Result<MigrationLockedStateRepository, StateRepositoryError> {
        self.lock_for_state_write()
    }

    /// Completes directory setup before granting any state-writing capability.
    fn lock_for_state_write(&self) -> Result<MigrationLockedStateRepository, StateRepositoryError> {
        #[cfg(test)]
        crate::test_support::assert_mutation_allowed();
        #[cfg(unix)]
        state_directory::ensure_durable(self.state_directory.as_ref())?;
        #[cfg(windows)]
        fs::create_dir_all(self.state_directory.as_ref()).map_err(|source| {
            StateRepositoryError::StateDirectoryIo {
                path: self.state_directory.as_ref().to_path_buf(),
                source,
            }
        })?;
        let metadata = fs::metadata(self.state_directory.as_ref()).map_err(|source| {
            StateRepositoryError::StateDirectoryIo {
                path: self.state_directory.as_ref().to_path_buf(),
                source,
            }
        })?;
        if !metadata.is_dir() {
            return Err(StateRepositoryError::StateDirectoryNotDirectory {
                path: self.state_directory.as_ref().to_path_buf(),
            });
        }
        Ok(MigrationLockedStateRepository {
            repository: self.clone(),
            _lock: ExclusiveStateLock::acquire(&self.lock_file_path())?,
        })
    }

    /// Acquires the shared state lock for task and mixed operations.
    pub(crate) fn acquire_exclusive_for_task(
        &self,
    ) -> Result<MigrationLockedStateRepository, StateRepositoryError> {
        self.lock_for_state_write()
    }

    fn state_file_path(&self) -> PathBuf {
        self.state_directory.as_ref().join(STATE_FILE_NAME)
    }

    fn lock_file_path(&self) -> PathBuf {
        self.state_directory.as_ref().join(LOCK_FILE_NAME)
    }

    #[cfg(test)]
    pub(crate) fn fail_next_state_write_preflight(&mut self) {
        self.fail_state_write_preflight = true;
    }
}

/// Operation facts captured from a locked session, without another state-file read.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum OperationOutcome {
    Absent,
    Retained(OperationRecord),
    Closed(OperationRecord),
}

/// Whether a failed commit replaced the authoritative state file.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CommitFailureEffect {
    PreviousStateRetained,
    ReplacedDurabilityUnconfirmed,
}

/// A repository session that owns the exclusive state lock and its validated state.
pub(crate) struct LockedStateRepository {
    repository: StateRepository,
    state: PersistedState,
    _lock: ExclusiveStateLock,
    last_closed_operation: Option<OperationRecord>,
    #[cfg(test)]
    next_commit_fault: Option<CommitStage>,
    #[cfg(test)]
    commits_before_fault: usize,
    #[cfg(test)]
    fail_state_write_preflight: bool,
}

/// A lock session reserved for the explicit schema migration boundary.
pub(crate) struct MigrationLockedStateRepository {
    repository: StateRepository,
    _lock: ExclusiveStateLock,
}

impl MigrationLockedStateRepository {
    /// Returns an absent state as `None` for the first internal task operation.
    pub(crate) fn read_task_source(&self) -> Result<Option<Vec<u8>>, StateRepositoryError> {
        read_task_source_file(self.repository.state_file_path())
    }
}

fn read_task_source_file(path: PathBuf) -> Result<Option<Vec<u8>>, StateRepositoryError> {
    let named = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(source) if source.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(source) => return Err(StateRepositoryError::StateRead { path, source }),
    };
    if !named.is_file() || crate::filesystem::is_link_or_reparse_point(&named) {
        return Err(StateRepositoryError::StateRead {
            path,
            source: io::Error::other("task state is not a plain file"),
        });
    }
    read_task_plain_file(&path)
        .map(Some)
        .map_err(|source| StateRepositoryError::StateRead { path, source })
}

impl MigrationLockedStateRepository {
    /// Proves the state channel is writable before a task operation is recorded.
    pub(crate) fn preflight_task_writable(&self) -> Result<(), StateRepositoryError> {
        self._lock
            .file
            .sync_all()
            .map_err(|source| StateRepositoryError::StateWritePreflight {
                state_directory: self.repository.state_directory.as_ref().to_path_buf(),
                source,
            })?;
        let directory = self.repository.state_directory.as_ref();
        let metadata = fs::metadata(directory).map_err(|source| {
            StateRepositoryError::StateWritePreflight {
                state_directory: directory.to_path_buf(),
                source,
            }
        })?;
        if metadata.permissions().readonly() {
            return Err(StateRepositoryError::StateWritePreflight {
                state_directory: directory.to_path_buf(),
                source: io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "the state directory is read-only",
                ),
            });
        }
        match OpenOptions::new()
            .write(true)
            .open(self.repository.state_file_path())
        {
            Ok(file) => {
                file.sync_all()
                    .map_err(|source| StateRepositoryError::StateWritePreflight {
                        state_directory: directory.to_path_buf(),
                        source,
                    })
            }
            Err(source) if source.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(source) => Err(StateRepositoryError::StateWritePreflight {
                state_directory: directory.to_path_buf(),
                source,
            }),
        }
    }

    /// Atomically publishes a fully validated task state generation under the held lock.
    pub(crate) fn publish_task_candidate(
        &self,
        expected_source: Option<&[u8]>,
        candidate: &[u8],
        validate: impl Fn(&[u8]) -> Result<(), String>,
    ) -> Result<(), StateRepositoryError> {
        self.publish_mixed_candidate(expected_source, candidate, validate, flush_state_directory)
    }

    pub(super) fn preflight_update_writable(&self) -> Result<(), StateRepositoryError> {
        self.preflight_task_writable()?;
        #[cfg(windows)]
        crate::filesystem::tree::flush_ntfs_directory(self.repository.state_directory.as_ref())
            .map_err(|source| StateRepositoryError::StateWritePreflight {
                state_directory: self.repository.state_directory.as_ref().to_path_buf(),
                source,
            })?;
        Ok(())
    }

    pub(super) fn publish_update_candidate(
        &self,
        expected_source: Option<&[u8]>,
        candidate: &[u8],
        validate: impl Fn(&[u8]) -> Result<(), String>,
    ) -> Result<(), StateRepositoryError> {
        #[cfg(unix)]
        let flush = flush_state_directory;
        #[cfg(windows)]
        let flush = crate::filesystem::tree::flush_ntfs_directory;
        self.publish_mixed_candidate(expected_source, candidate, validate, flush)
    }

    pub(super) fn publish_adoption_candidate(
        &self,
        expected_source: Option<&[u8]>,
        candidate: &[u8],
        validate: impl Fn(&[u8]) -> Result<(), String>,
    ) -> Result<(), StateRepositoryError> {
        #[cfg(unix)]
        let flush = flush_state_directory;
        #[cfg(windows)]
        let flush = crate::filesystem::tree::flush_ntfs_directory;
        #[cfg(windows)]
        flush(self.repository.state_directory.as_ref()).map_err(|source| {
            StateRepositoryError::StateWritePreflight {
                state_directory: self.repository.state_directory.as_ref().to_path_buf(),
                source,
            }
        })?;
        self.publish_mixed_candidate(expected_source, candidate, validate, flush)
    }

    fn publish_mixed_candidate(
        &self,
        expected_source: Option<&[u8]>,
        candidate: &[u8],
        validate: impl Fn(&[u8]) -> Result<(), String>,
        flush_directory: impl FnOnce(&Path) -> io::Result<()>,
    ) -> Result<(), StateRepositoryError> {
        let state_path = self.repository.state_file_path();
        let check_source = || -> Result<(), StateRepositoryError> {
            let actual = self.read_task_source()?;
            if actual.as_deref() != expected_source {
                return Err(StateRepositoryError::Commit(
                    CommitError::TaskSourceChanged {
                        path: state_path.clone(),
                    },
                ));
            }
            if actual.is_some() {
                let metadata = fs::symlink_metadata(&state_path).map_err(|source| {
                    StateRepositoryError::StateRead {
                        path: state_path.clone(),
                        source,
                    }
                })?;
                if !metadata.is_file() || crate::filesystem::is_link_or_reparse_point(&metadata) {
                    return Err(StateRepositoryError::Commit(CommitError::MigrationCheck {
                        path: state_path.clone(),
                        source: io::Error::other("task state is not a plain file"),
                    }));
                }
            }
            Ok(())
        };
        validate(candidate).map_err(|message| {
            StateRepositoryError::Commit(CommitError::MigrationCheck {
                path: state_path.clone(),
                source: io::Error::other(message),
            })
        })?;
        check_source()?;
        let temporary_path = migration_temporary_path(&self.repository)?;
        let mut temporary = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary_path)
            .map_err(|source| CommitError::TemporaryCreate {
                path: temporary_path.clone(),
                source,
            })?;
        let identity =
            crate::filesystem::EntryIdentity::from_file(&temporary).map_err(|source| {
                CommitError::MigrationCheck {
                    path: temporary_path.clone(),
                    source,
                }
            })?;
        let mut replaced = false;
        let result = (|| -> Result<(), StateRepositoryError> {
            temporary
                .write_all(candidate)
                .map_err(|source| CommitError::TemporaryWrite {
                    path: temporary_path.clone(),
                    source,
                })?;
            temporary
                .sync_all()
                .map_err(|source| CommitError::TemporaryFlush {
                    path: temporary_path.clone(),
                    source,
                })?;
            let reopened = read_task_plain_file(&temporary_path).map_err(|source| {
                CommitError::MigrationCheck {
                    path: temporary_path.clone(),
                    source,
                }
            })?;
            if reopened != candidate {
                return Err(StateRepositoryError::Commit(CommitError::MigrationCheck {
                    path: temporary_path.clone(),
                    source: io::Error::other("task temporary state bytes changed"),
                }));
            }
            validate(&reopened).map_err(|message| CommitError::MigrationCheck {
                path: temporary_path.clone(),
                source: io::Error::other(message),
            })?;
            check_source()?;
            if !identity.matches_path(&temporary_path) {
                return Err(CommitError::MigrationCheck {
                    path: temporary_path.clone(),
                    source: io::Error::other("task temporary state identity changed"),
                }
                .into());
            }
            #[cfg(test)]
            migration_publication_boundary(MigrationPublicationFault::Replace).map_err(
                |source| CommitError::StateReplacement {
                    temporary_path: temporary_path.clone(),
                    state_path: state_path.clone(),
                    source,
                },
            )?;
            replace_migration_file(&temporary_path, &state_path).map_err(|source| {
                CommitError::StateReplacement {
                    temporary_path: temporary_path.clone(),
                    state_path: state_path.clone(),
                    source,
                }
            })?;
            replaced = true;
            #[cfg(test)]
            migration_publication_boundary(MigrationPublicationFault::TaskDirectoryFlush).map_err(
                |source| CommitError::DirectoryFlushAfterReplacement {
                    state_directory: self.repository.state_directory.as_ref().to_path_buf(),
                    source,
                },
            )?;
            flush_directory(self.repository.state_directory.as_ref()).map_err(|source| {
                CommitError::DirectoryFlushAfterReplacement {
                    state_directory: self.repository.state_directory.as_ref().to_path_buf(),
                    source,
                }
            })?;
            #[cfg(test)]
            migration_publication_boundary(MigrationPublicationFault::PostPublicationValidation)
                .map_err(|source| CommitError::MigrationPostPublication {
                    path: state_path.clone(),
                    source,
                })?;
            Ok(())
        })();
        if result.is_err() && !replaced && identity.matches_path(&temporary_path) {
            let _ = fs::remove_file(&temporary_path);
        }
        result
    }

    /// Reads opaque legacy bytes while holding the exclusive state lock.
    pub(crate) fn read_source(&self) -> Result<Vec<u8>, StateRepositoryError> {
        self.repository.read_source_for_migration()
    }

    /// Validates and atomically publishes a current-schema migration candidate.
    pub(crate) fn publish_current(&self, candidate: &[u8]) -> Result<(), StateRepositoryError> {
        crate::state::validate_current_state_bytes(candidate).map_err(|source| {
            StateRepositoryError::InvalidState {
                path: self.repository.state_file_path(),
                source,
            }
        })?;
        let temporary_path = migration_temporary_path(&self.repository)?;
        let result = (|| {
            let mut temporary = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temporary_path)
                .map_err(|source| CommitError::TemporaryCreate {
                    path: temporary_path.clone(),
                    source,
                })?;
            temporary
                .write_all(candidate)
                .map_err(|source| CommitError::TemporaryWrite {
                    path: temporary_path.clone(),
                    source,
                })?;
            temporary
                .sync_all()
                .map_err(|source| CommitError::TemporaryFlush {
                    path: temporary_path.clone(),
                    source,
                })?;
            drop(temporary);
            read_state_file(&temporary_path).map_err(|source| {
                CommitError::TemporaryValidation {
                    path: temporary_path.clone(),
                    source: Box::new(source),
                }
            })?;
            fs::rename(&temporary_path, self.repository.state_file_path()).map_err(|source| {
                CommitError::StateReplacement {
                    temporary_path: temporary_path.clone(),
                    state_path: self.repository.state_file_path(),
                    source,
                }
            })?;
            flush_state_directory(self.repository.state_directory.as_ref()).map_err(|source| {
                CommitError::DirectoryFlushAfterReplacement {
                    state_directory: self.repository.state_directory.as_ref().to_path_buf(),
                    source,
                }
            })
        })();
        result.map_err(StateRepositoryError::Commit)
    }

    /// Publishes one migration-only generation after a caller-owned validator checks the reopened candidate.
    pub(crate) fn publish_migration_candidate(
        &self,
        expected_source: &[u8],
        candidate: &[u8],
        validate: impl Fn(&[u8]) -> Result<(), String>,
    ) -> Result<(), StateRepositoryError> {
        let state_path = self.repository.state_file_path();
        let check = |path: &Path, expected: &[u8]| -> Result<(), CommitError> {
            let metadata =
                fs::symlink_metadata(path).map_err(|source| CommitError::MigrationCheck {
                    path: path.to_path_buf(),
                    source,
                })?;
            if !metadata.is_file() || crate::filesystem::is_link_or_reparse_point(&metadata) {
                return Err(CommitError::MigrationCheck {
                    path: path.to_path_buf(),
                    source: io::Error::other("migration state is not a plain file"),
                });
            }
            let actual = fs::read(path).map_err(|source| CommitError::MigrationCheck {
                path: path.to_path_buf(),
                source,
            })?;
            if actual != expected {
                return Err(CommitError::MigrationCheck {
                    path: path.to_path_buf(),
                    source: io::Error::other("migration state bytes changed"),
                });
            }
            Ok(())
        };
        validate(candidate).map_err(|message| {
            StateRepositoryError::Commit(CommitError::MigrationCheck {
                path: state_path.clone(),
                source: io::Error::other(message),
            })
        })?;
        check(&state_path, expected_source).map_err(StateRepositoryError::Commit)?;
        let temporary_path = migration_temporary_path(&self.repository)?;
        let result = (|| {
            let mut temporary = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temporary_path)
                .map_err(|source| CommitError::TemporaryCreate {
                    path: temporary_path.clone(),
                    source,
                })?;
            temporary
                .write_all(candidate)
                .map_err(|source| CommitError::TemporaryWrite {
                    path: temporary_path.clone(),
                    source,
                })?;
            temporary
                .sync_all()
                .map_err(|source| CommitError::TemporaryFlush {
                    path: temporary_path.clone(),
                    source,
                })?;
            drop(temporary);
            check(&temporary_path, candidate)?;
            validate(
                &fs::read(&temporary_path).map_err(|source| CommitError::MigrationCheck {
                    path: temporary_path.clone(),
                    source,
                })?,
            )
            .map_err(|message| CommitError::MigrationCheck {
                path: temporary_path.clone(),
                source: io::Error::other(message),
            })?;
            check(&state_path, expected_source)?;
            check(&temporary_path, candidate)?;
            #[cfg(test)]
            migration_publication_boundary(MigrationPublicationFault::Replace).map_err(
                |source| CommitError::StateReplacement {
                    temporary_path: temporary_path.clone(),
                    state_path: state_path.clone(),
                    source,
                },
            )?;
            replace_migration_file(&temporary_path, &state_path).map_err(|source| {
                CommitError::StateReplacement {
                    temporary_path: temporary_path.clone(),
                    state_path: state_path.clone(),
                    source,
                }
            })?;
            flush_state_directory(self.repository.state_directory.as_ref()).map_err(|source| {
                CommitError::DirectoryFlushAfterReplacement {
                    state_directory: self.repository.state_directory.as_ref().to_path_buf(),
                    source,
                }
            })?;
            #[cfg(test)]
            migration_publication_boundary(MigrationPublicationFault::PostPublicationValidation)
                .map_err(|source| CommitError::MigrationPostPublication {
                    path: state_path.clone(),
                    source,
                })?;
            check(&state_path, candidate).map_err(|error| {
                CommitError::MigrationPostPublication {
                    path: state_path.clone(),
                    source: io::Error::other(error.to_string()),
                }
            })?;
            validate(
                &fs::read(&state_path)
                    .map_err(|source| CommitError::MigrationCheck {
                        path: state_path.clone(),
                        source,
                    })
                    .map_err(|error| CommitError::MigrationPostPublication {
                        path: state_path.clone(),
                        source: io::Error::other(error.to_string()),
                    })?,
            )
            .map_err(|message| CommitError::MigrationPostPublication {
                path: state_path.clone(),
                source: io::Error::other(message),
            })
        })();
        result.map_err(StateRepositoryError::Commit)
    }
}

fn read_task_plain_file(path: &Path) -> io::Result<Vec<u8>> {
    let named = fs::symlink_metadata(path)?;
    if !named.is_file() || crate::filesystem::is_link_or_reparse_point(&named) {
        return Err(io::Error::other("task state entry is not a plain file"));
    }
    let named_identity = crate::filesystem::EntryIdentity::from_path(path)?;
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let mut file = options.open(path)?;
    let identity = crate::filesystem::EntryIdentity::from_file(&file)?;
    if !file.metadata()?.is_file() || identity != named_identity {
        return Err(io::Error::other(
            "task state entry identity changed before read",
        ));
    }
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(&mut file, &mut bytes)?;
    if !identity.matches_path(path) {
        return Err(io::Error::other(
            "task state entry identity changed during read",
        ));
    }
    Ok(bytes)
}

#[cfg(unix)]
fn replace_migration_file(temporary: &Path, final_path: &Path) -> io::Result<()> {
    fs::rename(temporary, final_path)
}

#[cfg(windows)]
fn replace_migration_file(temporary: &Path, final_path: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{MOVEFILE_REPLACE_EXISTING, MoveFileExW};
    let source = temporary
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect::<Vec<_>>();
    let destination = final_path
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect::<Vec<_>>();
    if unsafe {
        MoveFileExW(
            source.as_ptr(),
            destination.as_ptr(),
            MOVEFILE_REPLACE_EXISTING,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn migration_temporary_path(repository: &StateRepository) -> Result<PathBuf, StateRepositoryError> {
    let pid = std::process::id();
    for _ in 0..MAX_TEMPORARY_NAME_ATTEMPTS {
        let nonce = NEXT_TEMPORARY_NONCE.fetch_add(1, Ordering::Relaxed);
        let path = repository
            .state_directory
            .as_ref()
            .join(format!(".loadout-state-migrate-{pid}-{nonce}.tmp"));
        if !path.exists() {
            return Ok(path);
        }
    }
    Err(StateRepositoryError::Commit(
        CommitError::TemporaryNameExhausted {
            state_directory: repository.state_directory.as_ref().to_path_buf(),
        },
    ))
}

impl LockedStateRepository {
    /// Returns the latest complete state committed through this lock session.
    pub(crate) fn state(&self) -> &PersistedState {
        &self.state
    }

    #[cfg(test)]
    pub(crate) fn install_state_for_test(
        &mut self,
        known: KnownState,
        operation: OperationRecord,
    ) -> Result<(), StateRepositoryError> {
        let state = PersistedState::from_parts(known, Some(operation)).map_err(|source| {
            StateRepositoryError::InvalidState {
                path: self.repository.state_file_path(),
                source,
            }
        })?;
        self.commit_candidate(state)
    }

    pub(crate) fn operation_outcome(&self) -> OperationOutcome {
        match (&self.state.active_operation, &self.last_closed_operation) {
            (Some(operation), _) => OperationOutcome::Retained(operation.clone()),
            (None, Some(operation)) => OperationOutcome::Closed(operation.clone()),
            (None, None) => OperationOutcome::Absent,
        }
    }

    /// Proves that the locked repository can use its durable-state channel without creating an operation record or changing `state.json`.
    ///
    /// A read-only state directory or state file is rejected before confirmation. These are snapshots: ACL, permission, or storage changes can still occur later and are handled by the operation-record protocol.
    pub(crate) fn preflight_writable(&mut self) -> Result<(), StateRepositoryError> {
        #[cfg(test)]
        crate::test_support::assert_mutation_allowed();
        #[cfg(test)]
        if std::mem::take(&mut self.fail_state_write_preflight) {
            return Err(StateRepositoryError::StateWritePreflight {
                state_directory: self.repository.state_directory.as_ref().to_path_buf(),
                source: io::Error::other("injected state write preflight failure"),
            });
        }

        self._lock
            .file
            .sync_all()
            .map_err(|source| StateRepositoryError::StateWritePreflight {
                state_directory: self.repository.state_directory.as_ref().to_path_buf(),
                source,
            })?;

        let directory_metadata =
            fs::metadata(self.repository.state_directory.as_ref()).map_err(|source| {
                StateRepositoryError::StateWritePreflight {
                    state_directory: self.repository.state_directory.as_ref().to_path_buf(),
                    source,
                }
            })?;
        if directory_metadata.permissions().readonly() {
            return Err(StateRepositoryError::StateWritePreflight {
                state_directory: self.repository.state_directory.as_ref().to_path_buf(),
                source: io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "the state directory is read-only",
                ),
            });
        }

        match OpenOptions::new()
            .write(true)
            .open(self.repository.state_file_path())
        {
            Ok(file) => {
                file.sync_all()
                    .map_err(|source| StateRepositoryError::StateWritePreflight {
                        state_directory: self.repository.state_directory.as_ref().to_path_buf(),
                        source,
                    })
            }
            Err(source) if source.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(source) => Err(StateRepositoryError::StateWritePreflight {
                state_directory: self.repository.state_directory.as_ref().to_path_buf(),
                source,
            }),
        }
    }

    /// Persists a fresh pending single-action operation before its executor work begins.
    pub(crate) fn begin_operation(
        &mut self,
        desired_hash: DesiredHash,
        action: &PlannedAction,
    ) -> Result<ActionId, StateRepositoryError> {
        let ids = self.begin_actions(desired_hash, std::slice::from_ref(action))?;
        Ok(ids[0].clone())
    }

    /// Records the complete execution sequence in one atomic commit. Returned IDs correspond to the supplied sequence; persisted object order is irrelevant.
    pub(crate) fn begin_actions(
        &mut self,
        desired_hash: DesiredHash,
        actions: &[PlannedAction],
    ) -> Result<Vec<ActionId>, StateRepositoryError> {
        let actions = actions
            .iter()
            .cloned()
            .map(PlannedResourceAction::from)
            .collect::<Vec<_>>();
        self.begin_resource_actions(desired_hash, &actions)
    }

    /// Records one complete mixed resource-action sequence before any executor work begins.
    pub(crate) fn begin_resource_actions(
        &mut self,
        desired_hash: DesiredHash,
        actions: &[PlannedResourceAction],
    ) -> Result<Vec<ActionId>, StateRepositoryError> {
        if self.state.active_operation.is_some() {
            return Err(StateRepositoryError::ActiveOperationPresent);
        }
        let (ids, operation) = self.build_resource_operation(desired_hash, actions)?;
        let mut candidate = self.state.clone();
        candidate.active_operation = Some(operation);
        self.commit_candidate(candidate)?;
        Ok(ids)
    }

    /// Builds pending action records entirely in memory before any state publication.
    fn build_resource_operation(
        &self,
        desired_hash: DesiredHash,
        actions: &[PlannedResourceAction],
    ) -> Result<(Vec<ActionId>, OperationRecord), StateRepositoryError> {
        let mut reserved = self
            .state
            .known()
            .resources()
            .map(|resource| resource.target_path().clone())
            .collect::<BTreeSet<_>>();
        for action in actions {
            for condition in action
                .preconditions()
                .into_iter()
                .chain(action.postconditions())
            {
                reserved.insert(condition.target_path().clone());
            }
        }
        let mut recorded = Vec::new();
        let mut ids = Vec::new();
        for (index, action) in actions.iter().enumerate() {
            let id = ActionId::parse(format!("a{}", index + 1))
                .map_err(StateRepositoryError::Operation)?;
            let facts = record_file_action(action, &reserved)?;
            if let Some(temporary) = facts.temporary_path() {
                reserved.insert(temporary.clone());
            }
            ids.push(id.clone());
            recorded.push((id, facts));
        }
        let operation = OperationRecord::from_actions(new_operation_id(), desired_hash, recorded)
            .map_err(StateRepositoryError::Operation)?;
        Ok((ids, operation))
    }

    /// Records an operation using a planner-selected resource-ID schedule.
    ///
    /// The repository only translates immutable resource identity to its durable
    /// action ID; it neither sorts nor derives a new execution order.
    pub(crate) fn begin_resource_actions_with_schedule(
        &mut self,
        desired_hash: DesiredHash,
        actions: &[PlannedResourceAction],
        schedule: &[String],
    ) -> Result<Vec<ActionId>, StateRepositoryError> {
        if self.state.active_operation.is_some() {
            return Err(StateRepositoryError::ActiveOperationPresent);
        }
        let (ids, operation) = self.build_resource_operation(desired_hash, actions)?;
        let by_resource = actions
            .iter()
            .zip(&ids)
            .map(|(action, id)| (action.resource_id().as_str(), id.clone()))
            .collect::<std::collections::BTreeMap<_, _>>();
        let scheduled = schedule
            .iter()
            .map(|resource_id| {
                by_resource.get(resource_id.as_str()).cloned().ok_or(
                    StateRepositoryError::Operation(OperationRecordError::InvalidSchedule),
                )
            })
            .collect::<Result<Vec<_>, _>>()?;
        let mut candidate = self.state.clone();
        let actions = operation
            .actions()
            .map(|(id, action)| (id.clone(), action.clone()));
        candidate.active_operation = Some(
            OperationRecord::from_actions_with_schedule(
                operation.id().clone(),
                operation.desired_hash().clone(),
                actions,
                scheduled,
            )
            .map_err(StateRepositoryError::Operation)?,
        );
        self.commit_candidate(candidate)?;
        Ok(ids)
    }

    /// Records the complete graph-backed operation before execution starts.
    pub(crate) fn begin_resource_actions_with_graph(
        &mut self,
        desired_hash: DesiredHash,
        actions: &[PlannedResourceAction],
        graph: PlannedActionGraph,
    ) -> Result<Vec<ActionId>, StateRepositoryError> {
        if self.state.active_operation.is_some() {
            return Err(StateRepositoryError::ActiveOperationPresent);
        }
        let (ids, operation) = self.build_resource_operation(desired_hash, actions)?;
        let ids_by_resource = operation
            .actions()
            .map(|(id, action)| {
                (
                    action.resource_id().as_str().to_owned(),
                    id.as_str().to_owned(),
                )
            })
            .collect::<std::collections::BTreeMap<_, _>>();
        let action_id = |resource_id: &str| {
            ids_by_resource
                .get(resource_id)
                .cloned()
                .ok_or(StateRepositoryError::Operation(
                    OperationRecordError::InvalidGraph,
                ))
        };
        let mut graph = graph;
        for node in &mut graph.actions {
            node.id = action_id(node.resource_id.as_str())?;
        }
        graph.actions.sort_by(|left, right| left.id.cmp(&right.id));
        for edge in &mut graph.direct_edges {
            edge.from = action_id(&edge.from)?;
            edge.to = action_id(&edge.to)?;
        }
        graph.direct_edges.sort_by(|left, right| {
            (&left.from, &left.to, left.origin).cmp(&(&right.from, &right.to, right.origin))
        });
        for barrier in &mut graph.barriers {
            barrier.input = barrier
                .input
                .iter()
                .map(|id| action_id(id))
                .collect::<Result<_, _>>()?;
            barrier.output = barrier
                .output
                .iter()
                .map(|id| action_id(id))
                .collect::<Result<_, _>>()?;
            barrier.input.sort();
            barrier.output.sort();
        }
        graph.schedule = graph
            .schedule
            .iter()
            .map(|id| action_id(id))
            .collect::<Result<_, _>>()?;
        let scheduled = graph
            .schedule
            .iter()
            .map(|id| ActionId::parse(id.clone()).map_err(StateRepositoryError::Operation))
            .collect::<Result<Vec<_>, _>>()?;
        let actions = operation
            .actions()
            .map(|(id, action)| (id.clone(), action.clone()));
        let operation = OperationRecord::from_actions_with_schedule(
            operation.id().clone(),
            operation.desired_hash().clone(),
            actions,
            scheduled,
        )
        .map_err(StateRepositoryError::Operation)?;
        let operation = operation
            .with_graph(graph)
            .map_err(StateRepositoryError::Operation)?;
        let mut candidate = self.state.clone();
        candidate.active_operation = Some(operation);
        self.commit_candidate(candidate)?;
        Ok(ids)
    }

    pub(crate) fn allocate_temporary_sibling(
        target: &ResolvedPath,
        reserved: &BTreeSet<ResolvedPath>,
    ) -> Result<ResolvedPath, StateRepositoryError> {
        let parent = target.as_ref().parent().ok_or({
            StateRepositoryError::Operation(OperationRecordError::InvalidActionConditions {
                kind: ActionKind::ReplaceEffect,
            })
        })?;
        for _ in 0..MAX_TEMPORARY_NAME_ATTEMPTS {
            let nonce = NEXT_REPLACEMENT_NONCE.fetch_add(1, Ordering::Relaxed);
            let path = parent.join(format!(".loadout-replace-{}-{nonce}", std::process::id()));
            if !reserved.iter().any(|reserved| reserved.as_ref() == path) {
                return ResolvedPath::new(path).map_err(|_| {
                    StateRepositoryError::Operation(OperationRecordError::InvalidActionConditions {
                        kind: ActionKind::ReplaceEffect,
                    })
                });
            }
        }
        Err(StateRepositoryError::Operation(
            OperationRecordError::InvalidActionConditions {
                kind: ActionKind::ReplaceEffect,
            },
        ))
    }

    pub(crate) fn allocate_replacement_temporary_path(
        action: &PlannedAction,
        reserved: &BTreeSet<ResolvedPath>,
    ) -> Result<ResolvedPath, StateRepositoryError> {
        let target = action.preconditions().into_iter().next().ok_or_else(|| {
            StateRepositoryError::Operation(OperationRecordError::InvalidActionConditions {
                kind: action.kind(),
            })
        })?;
        let parent = target.target_path().as_ref().parent().ok_or_else(|| {
            StateRepositoryError::Operation(OperationRecordError::InvalidActionConditions {
                kind: action.kind(),
            })
        })?;
        for _ in 0..MAX_TEMPORARY_NAME_ATTEMPTS {
            let nonce = NEXT_REPLACEMENT_NONCE.fetch_add(1, Ordering::Relaxed);
            let path = parent.join(format!(".loadout-replace-{}-{nonce}", std::process::id()));
            if reserved.iter().any(|reserved| reserved.as_ref() == path) {
                continue;
            }
            match fs::symlink_metadata(&path) {
                Err(source) if source.kind() == io::ErrorKind::NotFound => {
                    return ResolvedPath::new(path).map_err(|_| {
                        StateRepositoryError::Operation(
                            OperationRecordError::InvalidActionConditions {
                                kind: action.kind(),
                            },
                        )
                    });
                }
                Ok(_) => continue,
                Err(source) => {
                    return Err(StateRepositoryError::StateDirectoryIo {
                        path: path.clone(),
                        source,
                    });
                }
            }
        }
        Err(StateRepositoryError::Operation(
            OperationRecordError::InvalidActionConditions {
                kind: action.kind(),
            },
        ))
    }

    /// Compatibility entry point for Slice 4's create-only coordinator.
    pub(crate) fn begin_create_operation(
        &mut self,
        desired_hash: DesiredHash,
        action: &PlannedAction,
    ) -> Result<ActionId, StateRepositoryError> {
        self.begin_operation(desired_hash, action)
    }

    /// Atomically records `running` before the executor attempts a mutation.
    pub(crate) fn mark_running(
        &mut self,
        action_id: &ActionId,
    ) -> Result<(), StateRepositoryError> {
        let mut candidate = self.state.clone();
        let operation = candidate
            .active_operation
            .as_mut()
            .ok_or(StateRepositoryError::NoActiveOperation)?;
        operation
            .mark_running(action_id)
            .map_err(StateRepositoryError::Operation)?;
        self.commit_candidate(candidate)
    }

    /// Atomically records verified staged-copy evidence before an old effect can be removed.
    pub(crate) fn mark_temporary_staged(
        &mut self,
        action_id: &ActionId,
    ) -> Result<(), StateRepositoryError> {
        let mut candidate = self.state.clone();
        candidate
            .active_operation
            .as_mut()
            .ok_or(StateRepositoryError::NoActiveOperation)?
            .mark_temporary_staged(action_id)
            .map_err(StateRepositoryError::Operation)?;
        self.commit_candidate(candidate)
    }

    /// Atomically records final publication intent immediately before its filesystem attempt.
    pub(crate) fn mark_publication_attempted(
        &mut self,
        action_id: &ActionId,
    ) -> Result<(), StateRepositoryError> {
        let mut candidate = self.state.clone();
        candidate
            .active_operation
            .as_mut()
            .ok_or(StateRepositoryError::NoActiveOperation)?
            .mark_publication_attempted(action_id)
            .map_err(StateRepositoryError::Operation)?;
        self.commit_candidate(candidate)
    }

    /// Atomically records a conclusive failed or uncertain result without changing Known state.
    pub(crate) fn mark_without_known(
        &mut self,
        action_id: &ActionId,
        status: ActionStatus,
    ) -> Result<(), StateRepositoryError> {
        let mut candidate = self.state.clone();
        let operation = candidate
            .active_operation
            .as_mut()
            .ok_or(StateRepositoryError::NoActiveOperation)?;
        operation
            .mark_without_known(action_id, status)
            .map_err(StateRepositoryError::Operation)?;
        self.commit_candidate(candidate)
    }

    /// Atomically records a graph-derived skipped status and its durable cause.
    pub(crate) fn mark_skipped(
        &mut self,
        action_id: &ActionId,
        reason: SkipReason,
    ) -> Result<(), StateRepositoryError> {
        let mut candidate = self.state.clone();
        candidate
            .active_operation
            .as_mut()
            .ok_or(StateRepositoryError::NoActiveOperation)?
            .mark_skipped(action_id, reason)
            .map_err(StateRepositoryError::Operation)?;
        self.commit_candidate(candidate)
    }

    /// Atomically commits a verified action's exact Known-state update and `succeeded` status.
    pub(crate) fn commit_succeeded(
        &mut self,
        action_id: &ActionId,
    ) -> Result<(), StateRepositoryError> {
        let mut candidate = self.state.clone();
        let update = candidate
            .active_operation
            .as_mut()
            .ok_or(StateRepositoryError::NoActiveOperation)?
            .mark_succeeded(action_id)
            .map_err(StateRepositoryError::Operation)?;
        candidate.known = match update {
            RecordedKnownStateUpdate::Upsert(known) => candidate
                .known
                .with_upserted(known)
                .map_err(StateRepositoryError::KnownState)?,
            RecordedKnownStateUpdate::UpsertCopy(known) => candidate
                .known
                .with_upserted_copy(known)
                .map_err(StateRepositoryError::KnownState)?,
            RecordedKnownStateUpdate::RemoveExpected(known) => candidate
                .known
                .with_removed(&known)
                .map_err(StateRepositoryError::KnownState)?,
            RecordedKnownStateUpdate::RemoveExpectedCopy(known) => candidate
                .known
                .with_removed_copy(&known)
                .map_err(StateRepositoryError::KnownState)?,
            RecordedKnownStateUpdate::RemoveMissing { resource_id } => candidate
                .known
                .with_missing_resource_removed(&resource_id)
                .map_err(StateRepositoryError::KnownState)?,
            RecordedKnownStateUpdate::ReplaceIdentity {
                old_resource,
                new_resource,
            } => candidate
                .known
                .with_replaced_identity(&old_resource, new_resource)
                .map_err(StateRepositoryError::KnownState)?,
            RecordedKnownStateUpdate::UpsertDirectoryLink(known) => candidate
                .known
                .with_upserted_directory_link(known)
                .map_err(StateRepositoryError::KnownState)?,
            RecordedKnownStateUpdate::RemoveExpectedDirectoryLink(known) => candidate
                .known
                .with_removed_directory_link(&known)
                .map_err(StateRepositoryError::KnownState)?,
            RecordedKnownStateUpdate::ReplaceDirectoryIdentity {
                old_resource,
                new_resource,
            } => candidate
                .known
                .with_replaced_directory_identity(&old_resource, new_resource)
                .map_err(StateRepositoryError::KnownState)?,
            RecordedKnownStateUpdate::ReplaceDirectoryIdentityById {
                old_resource_id,
                new_resource,
            } => candidate
                .known
                .with_directory_identity_replaced_by_id(&old_resource_id, new_resource)
                .map_err(StateRepositoryError::KnownState)?,
        };
        if let Some(operation) = candidate.active_operation.as_ref()
            && operation.graph().is_some()
        {
            let (authority, delta) = operation
                .topology_for_action(action_id)
                .map_err(StateRepositoryError::Operation)?;
            let topology = candidate
                .known
                .topology()
                .transition(authority, delta)
                .map_err(|_| StateRepositoryError::Operation(OperationRecordError::InvalidGraph))?;
            candidate.known = candidate.known.clone().with_topology(topology);
        }
        self.commit_candidate(candidate)
    }

    /// Compatibility entry point for Slice 4's create-only coordinator.
    pub(crate) fn commit_create_succeeded(
        &mut self,
        action_id: &ActionId,
    ) -> Result<(), StateRepositoryError> {
        self.commit_succeeded(action_id)
    }

    /// Removes a completed operation only when no action remains pending, running, or uncertain.
    pub(crate) fn close_finished_operation(&mut self) -> Result<(), StateRepositoryError> {
        let mut candidate = self.state.clone();
        let operation = candidate
            .active_operation
            .as_ref()
            .ok_or(StateRepositoryError::NoActiveOperation)?;
        if !operation.can_close() {
            return Err(StateRepositoryError::OperationNotCloseable);
        }
        let closed = operation.clone();
        candidate.active_operation = None;
        let result = self.commit_candidate(candidate);
        // The state may have been replaced even when its directory flush failed.
        if self.state.active_operation.is_none() {
            self.last_closed_operation = Some(closed);
        }
        result
    }

    fn commit_candidate(&mut self, candidate: PersistedState) -> Result<(), StateRepositoryError> {
        match self.write_state_atomically(&candidate) {
            Ok(()) => {
                self.state = candidate;
                Ok(())
            }
            Err(error) if error.replacement_completed() => {
                // A directory flush can report an error after the atomic replacement.
                // Keep memory aligned with the complete state file while surfacing that its final durability could not be proven.
                self.state = candidate;
                Err(StateRepositoryError::Commit(error))
            }
            Err(error) => Err(StateRepositoryError::Commit(error)),
        }
    }

    fn write_state_atomically(&mut self, state: &PersistedState) -> Result<(), CommitError> {
        #[cfg(test)]
        crate::test_support::assert_mutation_allowed();
        let document = StateDocument::from_state(state)?;
        let encoded = serde_json::to_vec(&document).map_err(CommitError::Serialize)?;
        let temporary_path = self.unique_temporary_path()?;
        let result = (|| {
            #[cfg(all(test, unix))]
            crate::test_support::execution_boundary(
                crate::test_support::ExecutionBoundary::BeforeCommit,
            )
            .map_err(|source| CommitError::TemporaryCreate {
                path: temporary_path.clone(),
                source,
            })?;
            self.fail_at(CommitStage::CreateTemporary)?;
            let mut temporary = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temporary_path)
                .map_err(|source| CommitError::TemporaryCreate {
                    path: temporary_path.clone(),
                    source,
                })?;

            self.fail_at(CommitStage::WriteTemporary)?;
            temporary
                .write_all(&encoded)
                .map_err(|source| CommitError::TemporaryWrite {
                    path: temporary_path.clone(),
                    source,
                })?;

            self.fail_at(CommitStage::FlushTemporary)?;
            temporary
                .sync_all()
                .map_err(|source| CommitError::TemporaryFlush {
                    path: temporary_path.clone(),
                    source,
                })?;
            drop(temporary);

            self.fail_at(CommitStage::ReopenAndValidate)?;
            read_state_file(&temporary_path).map_err(|source| {
                CommitError::TemporaryValidation {
                    path: temporary_path.clone(),
                    source: Box::new(source),
                }
            })?;

            self.fail_at(CommitStage::ReplaceState)?;
            fs::rename(&temporary_path, self.repository.state_file_path()).map_err(|source| {
                CommitError::StateReplacement {
                    temporary_path: temporary_path.clone(),
                    state_path: self.repository.state_file_path(),
                    source,
                }
            })?;
            self.fail_at(CommitStage::FlushDirectory)?;
            flush_state_directory(self.repository.state_directory.as_ref()).map_err(|source| {
                CommitError::DirectoryFlushAfterReplacement {
                    state_directory: self.repository.state_directory.as_ref().to_path_buf(),
                    source,
                }
            })?;
            Ok(())
        })();

        // Do not remove a failed temporary path.  `create_new` establishes ownership only at creation time; an outside actor could replace the path before cleanup.  Leaving an unreferenced state-directory entry is safer than deleting an entry whose ownership can no longer be proved.  Future commits use a fresh unique temporary name.
        result
    }

    fn unique_temporary_path(&self) -> Result<PathBuf, CommitError> {
        let pid = std::process::id();
        for _ in 0..MAX_TEMPORARY_NAME_ATTEMPTS {
            let nonce = NEXT_TEMPORARY_NONCE.fetch_add(1, Ordering::Relaxed);
            let path = self
                .repository
                .state_directory
                .as_ref()
                .join(format!(".loadout-state-{pid}-{nonce}.tmp"));
            if !path.exists() {
                return Ok(path);
            }
        }
        Err(CommitError::TemporaryNameExhausted {
            state_directory: self.repository.state_directory.as_ref().to_path_buf(),
        })
    }

    #[cfg(test)]
    fn fail_at(&mut self, stage: CommitStage) -> Result<(), CommitError> {
        if self.commits_before_fault != 0 {
            if stage == CommitStage::FlushDirectory {
                self.commits_before_fault -= 1;
            }
            return Ok(());
        }
        if self.next_commit_fault == Some(stage) {
            self.next_commit_fault = None;
            return Err(CommitError::Injected { stage });
        }
        Ok(())
    }

    #[cfg(not(test))]
    fn fail_at(&mut self, _: CommitStage) -> Result<(), CommitError> {
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn fail_next_commit_at(&mut self, stage: CommitStage) {
        self.next_commit_fault = Some(stage);
        self.commits_before_fault = 0;
    }

    #[cfg(test)]
    pub(crate) fn fail_commit_after(&mut self, successful_commits: usize, stage: CommitStage) {
        self.fail_next_commit_at(stage);
        self.commits_before_fault = successful_commits;
    }
}

fn read_state_file(path: &Path) -> Result<PersistedState, StateRepositoryError> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(source) if source.kind() == io::ErrorKind::NotFound => {
            return Ok(PersistedState::empty());
        }
        Err(source) => {
            return Err(StateRepositoryError::StateRead {
                path: path.to_path_buf(),
                source,
            });
        }
    };
    crate::strict_json::reject_duplicate_keys(&bytes).map_err(|source| {
        StateRepositoryError::InvalidStateJson {
            path: path.to_path_buf(),
            source,
        }
    })?;
    let actual =
        decode_schema_version(&bytes).map_err(|source| StateRepositoryError::InvalidStateJson {
            path: path.to_path_buf(),
            source,
        })?;
    if actual != CURRENT_MANAGED_GENERATION {
        return Err(StateRepositoryError::InvalidState {
            path: path.to_path_buf(),
            source: StateDecodeError::UnsupportedSchemaVersion { actual },
        });
    }
    let document = serde_json::from_slice::<StateDocument>(&bytes).map_err(|source| {
        StateRepositoryError::InvalidStateJson {
            path: path.to_path_buf(),
            source,
        }
    })?;
    document
        .into_state()
        .map_err(|source| StateRepositoryError::InvalidState {
            path: path.to_path_buf(),
            source,
        })
}

fn flush_state_directory(state_directory: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        File::open(state_directory)?.sync_all()
    }
    #[cfg(windows)]
    {
        let _ = state_directory;
        Ok(())
    }
}

pub(crate) fn new_operation_id() -> OperationId {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let nonce = NEXT_OPERATION_NONCE.fetch_add(1, Ordering::Relaxed);
    OperationId::parse(format!("op-{}-{timestamp}-{nonce}", std::process::id()))
        .expect("generated operation IDs are always non-empty")
}

fn record_file_action(
    action: &PlannedResourceAction,
    reserved: &BTreeSet<ResolvedPath>,
) -> Result<RecordedAction, StateRepositoryError> {
    let facts = match action {
        PlannedResourceAction::Task(_) | PlannedResourceAction::DirectoryCopy(_) => {
            Err(OperationRecordError::UnsupportedActionKind {
                kind: action.kind(),
            })
        }
        PlannedResourceAction::FileLink(link) => match link.kind() {
            ActionKind::ReplaceLink => RecordedAction::replace_link(
                link,
                LockedStateRepository::allocate_replacement_temporary_path(link, reserved)?,
            ),
            ActionKind::ReplaceOwnership => {
                let temporary = if link.preconditions() == link.postconditions() {
                    None
                } else {
                    Some(LockedStateRepository::allocate_replacement_temporary_path(
                        link, reserved,
                    )?)
                };
                RecordedAction::replace_ownership(link, temporary)
            }
            ActionKind::RelocateLink => RecordedAction::relocate_link(link),
            ActionKind::Noop => {
                Err(OperationRecordError::UnsupportedActionKind { kind: link.kind() })
            }
            _ => RecordedAction::from_action(link),
        },
        PlannedResourceAction::FileCopy(copy) => match copy.kind() {
            ActionKind::CreateCopy | ActionKind::ReplaceCopy | ActionKind::RelocateCopy => {
                let target = copy
                    .desired()
                    .expect("materialized copies have a desired target")
                    .target_path();
                let temporary =
                    LockedStateRepository::allocate_temporary_sibling(target, reserved)?;
                RecordedAction::copy(copy, temporary)
            }
            ActionKind::RemoveCopy | ActionKind::ForgetMissing => {
                RecordedAction::copy_removal(copy)
            }
            _ => Err(OperationRecordError::UnsupportedActionKind { kind: copy.kind() }),
        },
        PlannedResourceAction::DirectoryLink(directory) => {
            let temporary = matches!(directory.kind(), ActionKind::ReplaceDirectoryLink)
                || matches!(directory, crate::domain::plan::PlannedDirectoryLinkAction::ReplaceOwnership { desired, previous } if desired.link_target() != previous.link_target());
            let temporary = temporary
                .then(|| {
                    LockedStateRepository::allocate_temporary_sibling(
                        directory.touched_targets()[0],
                        reserved,
                    )
                })
                .transpose()?;
            RecordedAction::directory_link(directory, temporary)
        }
        PlannedResourceAction::ReplaceEffect(handoff) => {
            let temporary = matches!(
                handoff.final_effect(),
                crate::domain::desired::ResolvedResource::FileCopy(_)
            )
            .then(|| {
                LockedStateRepository::allocate_temporary_sibling(
                    handoff
                        .final_effect()
                        .target_path()
                        .expect("file handoff has a target"),
                    reserved,
                )
            })
            .transpose()?;
            RecordedAction::replace_effect(handoff, temporary)
        }
    };
    facts.map_err(StateRepositoryError::Operation)
}

/// Builds file records under the caller's task-state lock using the same allocation rules as file-only operations.
pub(crate) fn build_file_records_for_task(
    known: &KnownState,
    actions: &[(String, PlannedResourceAction)],
) -> Result<std::collections::BTreeMap<String, RecordedAction>, StateRepositoryError> {
    let mut reserved = known
        .resources()
        .map(|resource| resource.target_path().clone())
        .collect::<BTreeSet<_>>();
    for (_, action) in actions {
        for condition in action
            .preconditions()
            .into_iter()
            .chain(action.postconditions())
        {
            reserved.insert(condition.target_path().clone());
        }
    }
    let mut records = std::collections::BTreeMap::new();
    for (id, action) in actions {
        ActionId::parse(id.clone()).map_err(StateRepositoryError::Operation)?;
        let record = record_file_action(action, &reserved)?;
        if let Some(temporary) = record.temporary_path() {
            reserved.insert(temporary.clone());
        }
        if records.insert(id.clone(), record).is_some() {
            return Err(StateRepositoryError::Operation(
                OperationRecordError::InvalidGraph,
            ));
        }
    }
    Ok(records)
}

pub(super) fn validate_succeeded_actions(
    known: &KnownState,
    operation: &OperationRecord,
) -> Result<(), StateDecodeError> {
    for (action_id, action) in operation.actions() {
        if action.status() != ActionStatus::Succeeded {
            continue;
        }
        let update = action
            .known_state_update_after_success()
            .map_err(StateDecodeError::InvalidOperation)?;
        let matches = match update {
            RecordedKnownStateUpdate::Upsert(expected) => {
                known.get(expected.resource_id()) == Some(&expected)
            }
            RecordedKnownStateUpdate::UpsertCopy(expected) => {
                known.get_variant(expected.resource_id())
                    == Some(&crate::domain::known::KnownResource::FileCopy(expected))
            }
            RecordedKnownStateUpdate::RemoveExpected(expected) => {
                known.get(expected.resource_id()).is_none()
            }
            RecordedKnownStateUpdate::RemoveExpectedCopy(expected) => {
                known.get_variant(expected.resource_id()).is_none()
            }
            RecordedKnownStateUpdate::RemoveMissing { resource_id } => {
                if action.copy_removal_facts().is_some() {
                    known.get_variant(&resource_id).is_none()
                } else {
                    known.get(&resource_id).is_none()
                }
            }
            RecordedKnownStateUpdate::ReplaceIdentity {
                old_resource,
                new_resource,
            } => {
                known.get(old_resource.resource_id()).is_none()
                    && known.get(new_resource.resource_id()) == Some(&new_resource)
            }
            RecordedKnownStateUpdate::UpsertDirectoryLink(expected) => {
                known.get_variant(expected.resource_id())
                    == Some(&crate::domain::known::KnownResource::DirectoryLink(
                        expected,
                    ))
            }
            RecordedKnownStateUpdate::RemoveExpectedDirectoryLink(expected) => {
                known.get_variant(expected.resource_id()).is_none()
            }
            RecordedKnownStateUpdate::ReplaceDirectoryIdentity {
                old_resource,
                new_resource,
            } => {
                known.get_variant(old_resource.resource_id()).is_none()
                    && known.get_variant(new_resource.resource_id())
                        == Some(&crate::domain::known::KnownResource::DirectoryLink(
                            new_resource,
                        ))
            }
            RecordedKnownStateUpdate::ReplaceDirectoryIdentityById {
                old_resource_id,
                new_resource,
            } => {
                known.get_variant(&old_resource_id).is_none()
                    && known.get_variant(new_resource.resource_id())
                        == Some(&crate::domain::known::KnownResource::DirectoryLink(
                            new_resource,
                        ))
            }
        };
        if !matches {
            return Err(StateDecodeError::SucceededActionKnownMismatch {
                action_id: action_id.as_str().to_owned(),
                resource_id: action.resource_id().clone(),
            });
        }
    }
    Ok(())
}

/// A pending, running, failed, skipped, or uncertain stale action must retain the exact Known fact it was authorized to remove. Otherwise a corrupted record could be completed against a different historical resource.
pub(super) fn validate_unfinished_stale_action_known_state(
    known: &KnownState,
    operation: &OperationRecord,
) -> Result<(), StateDecodeError> {
    for (action_id, action) in operation.actions() {
        if action.status() == ActionStatus::Succeeded {
            continue;
        }

        let mismatch = |handoff_reason| StateDecodeError::ActiveActionKnownMismatch {
            action_id: action_id.as_str().to_owned(),
            resource_id: action.resource_id().clone(),
            handoff_reason,
        };
        let matches = match action.kind() {
            ActionKind::RemoveLink => match action
                .known_state_update_after_success()
                .map_err(StateDecodeError::InvalidOperation)?
            {
                RecordedKnownStateUpdate::RemoveExpected(expected) => {
                    known.get(expected.resource_id()) == Some(&expected)
                }
                _ => unreachable!("a validated remove action has an exact removal update"),
            },
            ActionKind::RemoveCopy => match action
                .known_state_update_after_success()
                .map_err(StateDecodeError::InvalidOperation)?
            {
                RecordedKnownStateUpdate::RemoveExpectedCopy(expected) => {
                    known.get_variant(expected.resource_id())
                        == Some(&crate::domain::known::KnownResource::FileCopy(expected))
                }
                _ => unreachable!("a validated copy removal has an exact removal update"),
            },
            ActionKind::ForgetMissing => action.copy_removal_facts().map_or_else(
                || {
                    known
                        .get(action.resource_id())
                        .is_some_and(|resource| resource.target_path() == action.target_path())
                },
                |facts| {
                    crate::domain::known::KnownFileCopy::new(
                        action.resource_id().clone(),
                        facts.source_path().clone(),
                        facts.target_path().clone(),
                        facts.content_fingerprint().clone(),
                    )
                    .is_ok_and(|expected| {
                        known.get_variant(expected.resource_id())
                            == Some(&crate::domain::known::KnownResource::FileCopy(expected))
                    })
                },
            ),
            ActionKind::ReplaceLink => match action.replacement_facts() {
                Some(facts) => KnownFileLink::new(
                    action.resource_id().clone(),
                    facts.old_link_target().as_path().clone(),
                    facts.target_path().clone(),
                    facts.old_link_target().clone(),
                )
                .is_ok_and(|old_resource| {
                    known.get(old_resource.resource_id()) == Some(&old_resource)
                }),
                None => false,
            },
            ActionKind::ReplaceOwnership => {
                let old_matches = match action
                    .known_state_update_after_success()
                    .map_err(StateDecodeError::InvalidOperation)?
                {
                    RecordedKnownStateUpdate::ReplaceIdentity { old_resource, .. } => {
                        known.get(old_resource.resource_id()) == Some(&old_resource)
                    }
                    RecordedKnownStateUpdate::ReplaceDirectoryIdentity { old_resource, .. } => {
                        known.get_variant(old_resource.resource_id())
                            == Some(&crate::domain::known::KnownResource::DirectoryLink(old_resource))
                    }
                    _ => unreachable!("a validated ownership handoff has an identity replacement update"),
                };
                if !old_matches {
                    return Err(mismatch(Some("old Known effect differs from the recorded handoff")));
                }
                if known.get_variant(action.resource_id()).is_some() {
                    return Err(mismatch(Some("new resource ID is already registered in Known")));
                }
                true
            }
            ActionKind::RelocateLink => match action.relocation_facts() {
                Some(facts) => KnownFileLink::new(
                    action.resource_id().clone(),
                    facts.old_link_target().as_path().clone(),
                    facts.old_target_path().clone(),
                    facts.old_link_target().clone(),
                )
                .is_ok_and(|old_resource| {
                    known.get(old_resource.resource_id()) == Some(&old_resource)
                }),
                None => false,
            },
            ActionKind::ReplaceCopy | ActionKind::RelocateCopy => {
                action.copy_facts().is_some_and(|facts| {
                    facts.old_effect().is_some_and(|old_effect| {
                        known.get_variant(old_effect.resource_id()) == Some(old_effect)
                    })
                })
            }
            ActionKind::ReplaceEffect => action.effect_handoff_facts().is_some_and(|facts| {
                known.get_variant(facts.old_effect().resource_id()) == Some(facts.old_effect())
            }),
            ActionKind::CreateLink => true,
            ActionKind::CreateDirectoryLink => action.directory_link_facts().is_some_and(|facts| {
                facts.superseded_resource_id().is_none_or(|old_resource_id| {
                    matches!(known.get_variant(old_resource_id), Some(crate::domain::known::KnownResource::DirectoryLink(old)) if old.target_path() == action.target_path())
                })
            }),
            _ => true,
        };
        if !matches {
            return Err(mismatch(None));
        }
    }
    Ok(())
}

/// The reason state persistence or progress advancement could not proceed safely.
#[derive(Debug)]
pub(crate) enum StateRepositoryError {
    StateDirectoryIo {
        path: PathBuf,
        source: io::Error,
    },
    StateDirectoryNotDirectory {
        path: PathBuf,
    },
    StateWritePreflight {
        state_directory: PathBuf,
        source: io::Error,
    },
    LockIo {
        path: PathBuf,
        source: io::Error,
    },
    LockContended {
        path: PathBuf,
    },
    StateRead {
        path: PathBuf,
        source: io::Error,
    },
    InvalidStateJson {
        path: PathBuf,
        source: serde_json::Error,
    },
    InvalidState {
        path: PathBuf,
        source: StateDecodeError,
    },
    ActiveOperationPresent,
    NoActiveOperation,
    OperationNotCloseable,
    Operation(OperationRecordError),
    KnownState(KnownStateError),
    Commit(CommitError),
}

impl fmt::Display for StateRepositoryError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::StateDirectoryIo { path, source } => {
                write!(
                    formatter,
                    "cannot access state directory {}: {source}",
                    path.display()
                )
            }
            Self::StateDirectoryNotDirectory { path } => {
                write!(
                    formatter,
                    "state directory is not a directory: {}",
                    path.display()
                )
            }
            Self::StateWritePreflight {
                state_directory,
                source,
            } => write!(
                formatter,
                "state repository is not writable in {}: {source}",
                state_directory.display()
            ),
            Self::LockIo { path, source } => {
                write!(
                    formatter,
                    "cannot acquire state lock {}: {source}",
                    path.display()
                )
            }
            Self::LockContended { path } => {
                write!(formatter, "state lock is already held: {}", path.display())
            }
            Self::StateRead { path, source } => {
                write!(
                    formatter,
                    "cannot read state file {}: {source}",
                    path.display()
                )
            }
            Self::InvalidStateJson { path, source } => {
                write!(
                    formatter,
                    "invalid state JSON in {}: {source}",
                    path.display()
                )
            }
            Self::InvalidState { path, source } => {
                write!(formatter, "invalid state in {}: {source}", path.display())
            }
            Self::ActiveOperationPresent => {
                formatter.write_str("an active operation already exists")
            }
            Self::NoActiveOperation => formatter.write_str("there is no active operation"),
            Self::OperationNotCloseable => formatter.write_str(
                "an operation with pending, running, or uncertain actions cannot be closed",
            ),
            Self::Operation(error) => error.fmt(formatter),
            Self::KnownState(error) => error.fmt(formatter),
            Self::Commit(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for StateRepositoryError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::StateDirectoryIo { source, .. }
            | Self::StateWritePreflight { source, .. }
            | Self::LockIo { source, .. }
            | Self::StateRead { source, .. } => Some(source),
            Self::InvalidStateJson { source, .. } => Some(source),
            Self::InvalidState { source, .. } => Some(source),
            Self::Operation(error) => Some(error),
            Self::KnownState(error) => Some(error),
            Self::Commit(error) => Some(error),
            Self::StateDirectoryNotDirectory { .. }
            | Self::LockContended { .. }
            | Self::ActiveOperationPresent
            | Self::NoActiveOperation
            | Self::OperationNotCloseable => None,
        }
    }
}

/// A commit stage used by state durability tests.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CommitStage {
    CreateTemporary,
    WriteTemporary,
    FlushTemporary,
    ReopenAndValidate,
    ReplaceState,
    FlushDirectory,
}

/// The result of failing to atomically persist a complete state document.
#[derive(Debug)]
pub(crate) enum CommitError {
    Serialize(serde_json::Error),
    Hash(CanonicalHashError),
    NonUnicodePath {
        path: PathBuf,
    },
    TemporaryNameExhausted {
        state_directory: PathBuf,
    },
    TemporaryCreate {
        path: PathBuf,
        source: io::Error,
    },
    TemporaryWrite {
        path: PathBuf,
        source: io::Error,
    },
    TemporaryFlush {
        path: PathBuf,
        source: io::Error,
    },
    TemporaryValidation {
        path: PathBuf,
        source: Box<StateRepositoryError>,
    },
    MigrationCheck {
        path: PathBuf,
        source: io::Error,
    },
    TaskSourceChanged {
        path: PathBuf,
    },
    MigrationPostPublication {
        path: PathBuf,
        source: io::Error,
    },
    StateReplacement {
        temporary_path: PathBuf,
        state_path: PathBuf,
        source: io::Error,
    },
    #[cfg(unix)]
    StateDirectoryAncestorFlush {
        path: PathBuf,
        source: io::Error,
    },
    DirectoryFlushAfterReplacement {
        state_directory: PathBuf,
        source: io::Error,
    },
    UnsupportedOperationAction {
        kind: ActionKind,
    },
    #[cfg(test)]
    Injected {
        stage: CommitStage,
    },
}

impl CommitError {
    pub(crate) fn effect(&self) -> CommitFailureEffect {
        if self.replacement_completed() {
            CommitFailureEffect::ReplacedDurabilityUnconfirmed
        } else {
            CommitFailureEffect::PreviousStateRetained
        }
    }

    fn replacement_completed(&self) -> bool {
        let published = matches!(
            self,
            Self::DirectoryFlushAfterReplacement { .. } | Self::MigrationPostPublication { .. }
        );
        #[cfg(test)]
        {
            published
                || matches!(
                    self,
                    Self::Injected {
                        stage: CommitStage::FlushDirectory
                    }
                )
        }
        #[cfg(not(test))]
        {
            published
        }
    }
}

impl fmt::Display for CommitError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Serialize(error) => write!(formatter, "cannot serialize state: {error}"),
            Self::Hash(error) => write!(formatter, "cannot encode state hash: {error}"),
            Self::NonUnicodePath { path } => write!(
                formatter,
                "cannot serialize non-Unicode persisted path: {}",
                path.display()
            ),
            Self::TemporaryNameExhausted { state_directory } => write!(
                formatter,
                "could not allocate a unique temporary state file in {}",
                state_directory.display()
            ),
            Self::TemporaryCreate { path, source } => {
                write!(
                    formatter,
                    "cannot create temporary state file {}: {source}",
                    path.display()
                )
            }
            Self::TemporaryWrite { path, source } => {
                write!(
                    formatter,
                    "cannot write temporary state file {}: {source}",
                    path.display()
                )
            }
            Self::TemporaryFlush { path, source } => {
                write!(
                    formatter,
                    "cannot flush temporary state file {}: {source}",
                    path.display()
                )
            }
            Self::TemporaryValidation { path, source } => write!(
                formatter,
                "temporary state file {} failed validation: {source}",
                path.display()
            ),
            Self::MigrationCheck { path, source } => write!(
                formatter,
                "migration state check failed for {}: {source}",
                path.display()
            ),
            Self::TaskSourceChanged { path } => {
                write!(
                    formatter,
                    "state changed under the lock at {}",
                    path.display()
                )
            }
            Self::MigrationPostPublication { path, source } => write!(
                formatter,
                "migration state publication could not be verified at {}: {source}",
                path.display()
            ),
            Self::StateReplacement {
                temporary_path,
                state_path,
                source,
            } => write!(
                formatter,
                "cannot atomically replace state file {} with {}: {source}",
                state_path.display(),
                temporary_path.display()
            ),
            #[cfg(unix)]
            Self::StateDirectoryAncestorFlush { path, source } => write!(
                formatter,
                "cannot flush state directory ancestor {}: {source}",
                path.display()
            ),
            Self::DirectoryFlushAfterReplacement {
                state_directory,
                source,
            } => write!(
                formatter,
                "state file was replaced but state directory {} could not be flushed: {source}",
                state_directory.display()
            ),
            Self::UnsupportedOperationAction { kind } => {
                write!(
                    formatter,
                    "cannot serialize unsupported operation action {kind:?}"
                )
            }
            #[cfg(test)]
            Self::Injected { stage } => {
                write!(formatter, "injected state commit failure at {stage:?}")
            }
        }
    }
}

impl std::error::Error for CommitError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            #[cfg(unix)]
            Self::StateDirectoryAncestorFlush { source, .. } => Some(source),
            Self::Serialize(error) => Some(error),
            Self::Hash(error) => Some(error),
            Self::TemporaryCreate { source, .. }
            | Self::TemporaryWrite { source, .. }
            | Self::TemporaryFlush { source, .. }
            | Self::MigrationCheck { source, .. }
            | Self::MigrationPostPublication { source, .. }
            | Self::StateReplacement { source, .. }
            | Self::DirectoryFlushAfterReplacement { source, .. } => Some(source),
            Self::TemporaryValidation { source, .. } => Some(source.as_ref()),
            Self::NonUnicodePath { .. }
            | Self::TaskSourceChanged { .. }
            | Self::TemporaryNameExhausted { .. }
            | Self::UnsupportedOperationAction { .. } => None,
            #[cfg(test)]
            Self::Injected { .. } => None,
        }
    }
}

impl From<CommitError> for StateRepositoryError {
    fn from(error: CommitError) -> Self {
        Self::Commit(error)
    }
}

struct ExclusiveStateLock {
    file: File,
}

impl ExclusiveStateLock {
    fn acquire(path: &Path) -> Result<Self, StateRepositoryError> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .map_err(|source| StateRepositoryError::LockIo {
                path: path.to_path_buf(),
                source,
            })?;
        acquire_platform_lock(file, path)
    }
}

#[cfg(unix)]
fn acquire_platform_lock(
    file: File,
    path: &Path,
) -> Result<ExclusiveStateLock, StateRepositoryError> {
    use std::os::fd::AsRawFd;

    let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if result == 0 {
        return Ok(ExclusiveStateLock { file });
    }
    let source = io::Error::last_os_error();
    if source.kind() == io::ErrorKind::WouldBlock {
        Err(StateRepositoryError::LockContended {
            path: path.to_path_buf(),
        })
    } else {
        Err(StateRepositoryError::LockIo {
            path: path.to_path_buf(),
            source,
        })
    }
}

#[cfg(unix)]
impl Drop for ExclusiveStateLock {
    fn drop(&mut self) {
        use std::os::fd::AsRawFd;

        let _ = unsafe { libc::flock(self.file.as_raw_fd(), libc::LOCK_UN) };
    }
}

#[cfg(windows)]
fn acquire_platform_lock(
    file: File,
    path: &Path,
) -> Result<ExclusiveStateLock, StateRepositoryError> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{ERROR_LOCK_VIOLATION, GetLastError};
    use windows_sys::Win32::Storage::FileSystem::{
        LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, LockFileEx,
    };
    use windows_sys::Win32::System::IO::OVERLAPPED;

    let mut overlapped = OVERLAPPED::default();
    let result = unsafe {
        LockFileEx(
            file.as_raw_handle(),
            LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
            0,
            u32::MAX,
            u32::MAX,
            &mut overlapped,
        )
    };
    if result != 0 {
        return Ok(ExclusiveStateLock { file });
    }
    let error = unsafe { GetLastError() };
    if error == ERROR_LOCK_VIOLATION {
        Err(StateRepositoryError::LockContended {
            path: path.to_path_buf(),
        })
    } else {
        Err(StateRepositoryError::LockIo {
            path: path.to_path_buf(),
            source: io::Error::from_raw_os_error(error as i32),
        })
    }
}

#[cfg(windows)]
impl Drop for ExclusiveStateLock {
    fn drop(&mut self) {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::UnlockFileEx;
        use windows_sys::Win32::System::IO::OVERLAPPED;

        let mut overlapped = OVERLAPPED::default();
        let _ = unsafe {
            UnlockFileEx(
                self.file.as_raw_handle(),
                0,
                u32::MAX,
                u32::MAX,
                &mut overlapped,
            )
        };
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;
    use crate::domain::directory_link::ResolvedDirectoryLink;
    use crate::domain::file_copy::{ContentFingerprint, ResolvedFileCopy};
    use crate::domain::file_link::ResolvedFileLink;
    use crate::domain::hashes::definition_hash;
    use crate::domain::ids::FullyQualifiedResourceId;
    use crate::domain::known::{
        AppliedBarrier, AppliedLifecycleTopology, KnownDirectoryLink, KnownFileCopy, KnownFileLink,
        KnownResource, KnownState, StaleTopologySnapshot, TopologyAuthority,
        TopologyBarrierAdvance, TopologyBarrierReplacement, TopologyDelta,
    };
    use crate::domain::plan::{
        ActionRole, GraphAction, GraphBarrier, PlannedActionGraph, PlannedFileCopyAction,
        PlannedResourceAction, TargetCondition,
    };

    static NEXT_TEST_DIRECTORY: AtomicU64 = AtomicU64::new(0);

    struct TestStateDirectory {
        root: PathBuf,
    }

    impl TestStateDirectory {
        fn new() -> Self {
            let nonce = NEXT_TEST_DIRECTORY.fetch_add(1, Ordering::Relaxed);
            let root = std::env::temp_dir().join(format!(
                "loadout-state-repository-test-{}-{nonce}",
                std::process::id()
            ));
            fs::create_dir(&root).unwrap();
            Self { root }
        }

        fn state_path(&self) -> ResolvedPath {
            ResolvedPath::new(self.root.join("state")).unwrap()
        }

        fn repository(&self) -> StateRepository {
            StateRepository::new(self.state_path())
        }

        fn state_file(&self) -> PathBuf {
            self.root.join("state").join(STATE_FILE_NAME)
        }

        fn state_directory(&self) -> PathBuf {
            self.root.join("state")
        }
    }

    impl Drop for TestStateDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[cfg(unix)]
    #[test]
    fn adoption_publication_can_traverse_an_unreadable_existing_ancestor() {
        use std::os::unix::fs::PermissionsExt;

        for precreated in [false, true] {
            let fixture = TestStateDirectory::new();
            let ancestor = fixture.root.join("traverse");
            let existing_parent = ancestor.join("existing");
            let state = existing_parent.join("nested/state");
            fs::create_dir_all(if precreated { &state } else { &existing_parent }).unwrap();
            for directory in state
                .ancestors()
                .filter(|path| path.starts_with(&fixture.root) && path.exists())
            {
                flush_state_directory(directory).unwrap();
            }
            fs::set_permissions(&ancestor, fs::Permissions::from_mode(0o111)).unwrap();
            let result = StateRepository::new(ResolvedPath::new(state.clone()).unwrap())
                .acquire_exclusive_for_task()
                .and_then(|session| {
                    session.publish_adoption_candidate(None, b"candidate", |_| Ok(()))
                });
            fs::set_permissions(&ancestor, fs::Permissions::from_mode(0o700)).unwrap();
            result.unwrap();
            assert_eq!(fs::read(state.join(STATE_FILE_NAME)).unwrap(), b"candidate");
        }
    }

    #[test]
    fn adoption_publication_distinguishes_a_changed_snapshot_at_replacement() {
        let fixture = TestStateDirectory::new();
        let session = fixture.repository().acquire_exclusive_for_task().unwrap();
        fs::write(fixture.state_file(), b"old").unwrap();
        let checks = std::cell::Cell::new(0);
        let error = session
            .publish_adoption_candidate(Some(b"old"), b"candidate", |_| {
                checks.set(checks.get() + 1);
                if checks.get() == 2 {
                    fs::write(fixture.state_file(), b"externally changed").unwrap();
                }
                Ok(())
            })
            .unwrap_err();
        assert!(matches!(
            error,
            StateRepositoryError::Commit(CommitError::TaskSourceChanged { .. })
        ));
        assert_eq!(
            fs::read(fixture.state_file()).unwrap(),
            b"externally changed"
        );
        assert_eq!(fs::read_dir(fixture.state_directory()).unwrap().count(), 2);
    }

    #[test]
    fn adoption_publication_preserves_a_substituted_temporary_entry() {
        let fixture = TestStateDirectory::new();
        let session = fixture.repository().acquire_exclusive_for_task().unwrap();
        fs::write(fixture.state_file(), b"old").unwrap();
        let checks = std::cell::Cell::new(0);
        let substitution = std::cell::RefCell::new(None);
        let error = session
            .publish_adoption_candidate(Some(b"old"), b"candidate", |_| {
                checks.set(checks.get() + 1);
                if checks.get() == 2 {
                    let path = fs::read_dir(fixture.state_directory())
                        .unwrap()
                        .map(|entry| entry.unwrap().path())
                        .find(|path| path.extension().is_some_and(|ext| ext == "tmp"))
                        .unwrap();
                    fs::rename(&path, fixture.root.join("original")).unwrap();
                    fs::write(&path, b"external").unwrap();
                    *substitution.borrow_mut() = Some(path);
                }
                Ok(())
            })
            .unwrap_err();
        assert!(matches!(
            error,
            StateRepositoryError::Commit(CommitError::MigrationCheck { .. })
        ));
        assert_eq!(
            fs::read(substitution.into_inner().unwrap()).unwrap(),
            b"external"
        );
        assert_eq!(fs::read(fixture.state_file()).unwrap(), b"old");
    }

    fn path(root: &str, leaf: &str) -> ResolvedPath {
        ResolvedPath::new(std::env::temp_dir().join(root).join(leaf)).unwrap()
    }

    fn create_action() -> PlannedAction {
        create_action_from("git/config")
    }

    fn create_action_from(source: &str) -> PlannedAction {
        PlannedAction::create_link(
            ResolvedFileLink::new(
                FullyQualifiedResourceId::parse("base/git").unwrap(),
                path("loadout-state-store", source),
                path("loadout-state-home", ".gitconfig"),
            )
            .unwrap(),
        )
    }

    fn stale_action(kind: ActionKind) -> PlannedAction {
        let previous = KnownFileLink::from_resolved(
            &ResolvedFileLink::new(
                FullyQualifiedResourceId::parse("base/git").unwrap(),
                path("loadout-state-store", "git/config"),
                path("loadout-state-home", ".gitconfig"),
            )
            .unwrap(),
        );
        match kind {
            ActionKind::RemoveLink => PlannedAction::remove_link(previous),
            ActionKind::ForgetMissing => PlannedAction::forget_missing(previous),
            _ => panic!("test helper supports only Slice 5 stale actions"),
        }
    }

    fn replace_ownership_action(source: &str) -> PlannedAction {
        let previous = KnownFileLink::from_resolved(
            &ResolvedFileLink::new(
                FullyQualifiedResourceId::parse("base/git").unwrap(),
                path("loadout-state-store", "git/config"),
                path("loadout-state-home", ".gitconfig"),
            )
            .unwrap(),
        );
        let desired = ResolvedFileLink::new(
            FullyQualifiedResourceId::parse("base/git-renamed").unwrap(),
            path("loadout-state-store", source),
            path("loadout-state-home", ".gitconfig"),
        )
        .unwrap();
        PlannedAction::replace_ownership(desired, previous).unwrap()
    }

    fn relocate_action() -> PlannedAction {
        let previous = KnownFileLink::from_resolved(
            &ResolvedFileLink::new(
                FullyQualifiedResourceId::parse("base/git").unwrap(),
                path("loadout-state-store", "git/config"),
                path("loadout-state-home", ".gitconfig"),
            )
            .unwrap(),
        );
        let desired = ResolvedFileLink::new(
            FullyQualifiedResourceId::parse("base/git").unwrap(),
            path("loadout-state-store", "git/config"),
            path("loadout-state-home", ".config/gitconfig"),
        )
        .unwrap();
        PlannedAction::relocate_link(desired, previous).unwrap()
    }

    fn replace_action() -> PlannedAction {
        let previous = KnownFileLink::from_resolved(
            &ResolvedFileLink::new(
                FullyQualifiedResourceId::parse("base/git").unwrap(),
                path("loadout-state-store", "git/config"),
                path("loadout-state-home", ".gitconfig"),
            )
            .unwrap(),
        );
        let desired = ResolvedFileLink::new(
            FullyQualifiedResourceId::parse("base/git").unwrap(),
            path("loadout-state-store", "git/replacement"),
            path("loadout-state-home", ".gitconfig"),
        )
        .unwrap();
        PlannedAction::replace_link(desired, previous).unwrap()
    }

    fn desired_hash() -> DesiredHash {
        DesiredHash::parse(format!("sha256:{}", "a".repeat(64))).unwrap()
    }

    fn active_status(state: &PersistedState, action_id: &ActionId) -> ActionStatus {
        state
            .active_operation()
            .unwrap()
            .action(action_id)
            .unwrap()
            .status()
    }

    fn directory_create_record(
        root: &Path,
        status: ActionStatus,
    ) -> (RecordedAction, KnownDirectoryLink) {
        let desired = ResolvedDirectoryLink::new(
            FullyQualifiedResourceId::parse("base/nvim").unwrap(),
            ResolvedPath::new(root.join("store/nvim")).unwrap(),
            ResolvedPath::new(root.join("home/.config/nvim")).unwrap(),
        )
        .unwrap();
        let final_effect = KnownDirectoryLink::from_resolved(&desired);
        let action = RecordedAction::from_persisted_directory_link(
            ActionKind::CreateDirectoryLink,
            final_effect.resource_id().clone(),
            None,
            Some(final_effect.clone()),
            None,
            None,
            TargetCondition::Missing {
                target_path: final_effect.target_path().clone(),
            },
            TargetCondition::ExpectedDirectoryLink {
                target_path: final_effect.target_path().clone(),
                link_target: final_effect.link_target().clone(),
            },
            status,
        )
        .unwrap();
        (action, final_effect)
    }

    fn install_recorded_directory_action(
        locked: &mut LockedStateRepository,
        action: RecordedAction,
        known: KnownState,
    ) -> ActionId {
        let action_id = ActionId::parse("a1").unwrap();
        let operation = OperationRecord::from_actions(
            OperationId::parse("directory-operation").unwrap(),
            desired_hash(),
            [(action_id.clone(), action)],
        )
        .unwrap();
        locked
            .commit_candidate(PersistedState::from_parts(known, Some(operation)).unwrap())
            .unwrap();
        action_id
    }

    #[test]
    fn directory_link_records_persist_pending_running_terminal_states_and_atomic_known_update() {
        let workspace = TestStateDirectory::new();
        let repository = workspace.repository();
        let mut locked = repository.acquire_exclusive().unwrap();
        let (action, final_effect) =
            directory_create_record(&workspace.root, ActionStatus::Pending);
        let action_id = install_recorded_directory_action(
            &mut locked,
            action,
            KnownState::new(Vec::<KnownResource>::new()).unwrap(),
        );
        assert_eq!(
            active_status(&repository.load().unwrap(), &action_id),
            ActionStatus::Pending
        );
        locked.mark_running(&action_id).unwrap();
        assert_eq!(
            active_status(&repository.load().unwrap(), &action_id),
            ActionStatus::Running
        );
        locked.commit_succeeded(&action_id).unwrap();
        let succeeded = repository.load().unwrap();
        assert_eq!(
            active_status(&succeeded, &action_id),
            ActionStatus::Succeeded
        );
        assert!(succeeded.known().resources().any(|resource| {
            resource.resource_id() == final_effect.resource_id()
                && resource.target_path() == final_effect.target_path()
        }));

        locked.close_finished_operation().unwrap();
        let (action, _) = directory_create_record(&workspace.root, ActionStatus::Pending);
        let failed_id = install_recorded_directory_action(
            &mut locked,
            action,
            KnownState::new(Vec::<KnownResource>::new()).unwrap(),
        );
        locked.mark_running(&failed_id).unwrap();
        locked
            .mark_without_known(&failed_id, ActionStatus::Failed)
            .unwrap();
        assert_eq!(
            active_status(&repository.load().unwrap(), &failed_id),
            ActionStatus::Failed
        );

        locked.close_finished_operation().unwrap();
        let (action, _) = directory_create_record(&workspace.root, ActionStatus::Pending);
        let uncertain_id = install_recorded_directory_action(
            &mut locked,
            action,
            KnownState::new(Vec::<KnownResource>::new()).unwrap(),
        );
        locked.mark_running(&uncertain_id).unwrap();
        locked
            .mark_without_known(&uncertain_id, ActionStatus::Uncertain)
            .unwrap();
        let uncertain = repository.load().unwrap();
        assert_eq!(
            active_status(&uncertain, &uncertain_id),
            ActionStatus::Uncertain
        );
        assert!(uncertain.known().resources().next().is_none());
    }

    #[test]
    fn directory_link_success_commit_failure_retains_running_record_and_prior_known_state() {
        let workspace = TestStateDirectory::new();
        let repository = workspace.repository();
        let mut locked = repository.acquire_exclusive().unwrap();
        let (action, _) = directory_create_record(&workspace.root, ActionStatus::Pending);
        let action_id = install_recorded_directory_action(
            &mut locked,
            action,
            KnownState::new(Vec::<KnownResource>::new()).unwrap(),
        );
        locked.mark_running(&action_id).unwrap();
        locked.fail_next_commit_at(CommitStage::ReplaceState);
        assert!(locked.commit_succeeded(&action_id).is_err());
        let persisted = repository.load().unwrap();
        assert_eq!(active_status(&persisted, &action_id), ActionStatus::Running);
        assert!(persisted.known().resources().next().is_none());
    }

    #[test]
    fn directory_handoff_running_record_atomically_replaces_old_known_identity_on_success() {
        let workspace = TestStateDirectory::new();
        let repository = workspace.repository();
        let mut locked = repository.acquire_exclusive().unwrap();
        let target = ResolvedPath::new(workspace.root.join("home/.config/nvim")).unwrap();
        let old = KnownDirectoryLink::from_resolved(
            &ResolvedDirectoryLink::new(
                FullyQualifiedResourceId::parse("base/nvim-old").unwrap(),
                ResolvedPath::new(workspace.root.join("store/nvim")).unwrap(),
                target.clone(),
            )
            .unwrap(),
        );
        let final_effect = KnownDirectoryLink::from_resolved(
            &ResolvedDirectoryLink::new(
                FullyQualifiedResourceId::parse("base/nvim-new").unwrap(),
                ResolvedPath::new(workspace.root.join("store/nvim")).unwrap(),
                target,
            )
            .unwrap(),
        );
        let action = RecordedAction::from_persisted_directory_link(
            ActionKind::ReplaceOwnership,
            final_effect.resource_id().clone(),
            Some(old.clone()),
            Some(final_effect.clone()),
            Some(old.resource_id().clone()),
            None,
            TargetCondition::ExpectedDirectoryLink {
                target_path: old.target_path().clone(),
                link_target: old.link_target().clone(),
            },
            TargetCondition::ExpectedDirectoryLink {
                target_path: final_effect.target_path().clone(),
                link_target: final_effect.link_target().clone(),
            },
            ActionStatus::Running,
        )
        .unwrap();
        let action_id = install_recorded_directory_action(
            &mut locked,
            action,
            KnownState::new([old.clone()]).unwrap(),
        );
        locked.commit_succeeded(&action_id).unwrap();
        let state = repository.load().unwrap();
        assert_eq!(active_status(&state, &action_id), ActionStatus::Succeeded);
        assert!(state.known().get_variant(old.resource_id()).is_none());
        assert!(
            matches!(state.known().get_variant(final_effect.resource_id()),
            Some(KnownResource::DirectoryLink(effect)) if effect == &final_effect)
        );
    }

    #[test]
    fn begin_resource_actions_persists_a_pending_copy_with_a_unique_sibling() {
        let workspace = TestStateDirectory::new();
        let repository = workspace.repository();
        let mut locked = repository.acquire_exclusive().unwrap();
        let target = ResolvedPath::new(workspace.root.join("home/.config")).unwrap();
        let fingerprint = ContentFingerprint::parse(format!("sha256:{}", "b".repeat(64))).unwrap();
        let action = PlannedResourceAction::FileCopy(PlannedFileCopyAction::Create {
            desired: ResolvedFileCopy::new(
                FullyQualifiedResourceId::parse("base/config").unwrap(),
                ResolvedPath::new(workspace.root.join("store/config")).unwrap(),
                target.clone(),
                fingerprint.clone(),
            )
            .unwrap(),
        });

        let ids = locked
            .begin_resource_actions(desired_hash(), &[action])
            .unwrap();
        let state = repository.load().unwrap();
        let recorded = state.active_operation().unwrap().action(&ids[0]).unwrap();
        let facts = recorded.copy_facts().unwrap();
        assert_eq!(recorded.status(), ActionStatus::Pending);
        assert_eq!(facts.target_path(), &target);
        assert_eq!(facts.content_fingerprint(), &fingerprint);
        assert_ne!(facts.temporary_path(), &target);
        assert_eq!(
            facts.temporary_path().as_ref().parent(),
            target.as_ref().parent()
        );
    }

    #[test]
    fn begin_resource_actions_records_link_and_copy_in_one_pending_operation() {
        let workspace = TestStateDirectory::new();
        let repository = workspace.repository();
        let mut locked = repository.acquire_exclusive().unwrap();
        let copy_target = ResolvedPath::new(workspace.root.join("home/.config")).unwrap();
        let copy = PlannedFileCopyAction::Create {
            desired: ResolvedFileCopy::new(
                FullyQualifiedResourceId::parse("base/config").unwrap(),
                ResolvedPath::new(workspace.root.join("store/config")).unwrap(),
                copy_target.clone(),
                ContentFingerprint::parse(format!("sha256:{}", "b".repeat(64))).unwrap(),
            )
            .unwrap(),
        };
        let link = PlannedAction::create_link(
            ResolvedFileLink::new(
                FullyQualifiedResourceId::parse("base/git").unwrap(),
                ResolvedPath::new(workspace.root.join("store/gitconfig")).unwrap(),
                ResolvedPath::new(workspace.root.join("home/.gitconfig")).unwrap(),
            )
            .unwrap(),
        );

        let ids = locked
            .begin_resource_actions(
                desired_hash(),
                &[link.into(), PlannedResourceAction::FileCopy(copy)],
            )
            .unwrap();

        let state = repository.load().unwrap();
        let operation = state.active_operation().unwrap();
        assert_eq!(
            ids.iter().map(ActionId::as_str).collect::<Vec<_>>(),
            ["a1", "a2"]
        );
        assert!(
            operation
                .action(&ids[0])
                .unwrap()
                .temporary_path()
                .is_none()
        );
        let temporary = operation.action(&ids[1]).unwrap().temporary_path().unwrap();
        assert_ne!(temporary, &copy_target);
        assert_eq!(temporary.as_ref().parent(), copy_target.as_ref().parent());
    }

    #[test]
    fn graph_conversion_failure_does_not_persist_a_partial_operation() {
        let workspace = TestStateDirectory::new();
        let repository = workspace.repository();
        let mut locked = repository.acquire_exclusive().unwrap();
        let action = PlannedResourceAction::from(create_action());
        let graph = PlannedActionGraph {
            schedule: vec!["base/missing".into()],
            ..Default::default()
        };

        assert!(matches!(
            locked.begin_resource_actions_with_graph(desired_hash(), &[action], graph),
            Err(StateRepositoryError::Operation(
                OperationRecordError::InvalidGraph
            ))
        ));
        assert!(repository.load().unwrap().active_operation().is_none());
    }

    #[test]
    fn uncertain_action_retains_barrier_until_recorded_advance_is_recovered() {
        for terminal in [ActionStatus::Failed, ActionStatus::Uncertain] {
            let workspace = TestStateDirectory::new();
            let repository = workspace.repository();
            let existing = ResolvedFileLink::new(
                FullyQualifiedResourceId::parse("base/a").unwrap(),
                ResolvedPath::new(workspace.root.join("store/a")).unwrap(),
                ResolvedPath::new(workspace.root.join("home/.a")).unwrap(),
            )
            .unwrap();
            let before = AppliedBarrier {
                id: "stage/base/phase".to_owned(),
                after: Vec::new(),
                members: vec![existing.resource_id().clone()],
                origin: "stage",
            };
            let initial = KnownState::new([KnownFileLink::from_resolved(&existing)])
                .unwrap()
                .with_topology(
                    AppliedLifecycleTopology::try_new(
                        Vec::new(),
                        Vec::new(),
                        vec![before.clone()],
                        Vec::new(),
                    )
                    .unwrap(),
                );
            let desired = ResolvedFileLink::new(
                FullyQualifiedResourceId::parse("base/b").unwrap(),
                ResolvedPath::new(workspace.root.join("store/b")).unwrap(),
                ResolvedPath::new(workspace.root.join("home/.b")).unwrap(),
            )
            .unwrap();
            let action = PlannedAction::create_link(desired.clone());
            let mut after = before.clone();
            after.members.push(desired.resource_id().clone());
            let graph = PlannedActionGraph {
                actions: vec![GraphAction {
                    id: desired.resource_id().as_str().to_owned(),
                    resource_id: desired.resource_id().clone(),
                    role: ActionRole::CurrentCreate,
                    topology_authority: TopologyAuthority {
                        current_barriers: vec![before.clone()],
                        ..Default::default()
                    },
                    topology_delta: TopologyDelta {
                        advance_current_barriers: vec![
                            TopologyBarrierAdvance::new(before.clone(), after.clone()).unwrap(),
                        ],
                        ..Default::default()
                    },
                }],
                direct_edges: Vec::new(),
                barriers: vec![GraphBarrier {
                    id: before.id.clone(),
                    after: Vec::new(),
                    input: Vec::new(),
                    output: vec![desired.resource_id().as_str().to_owned()],
                    provenance: vec![before.id.clone()],
                }],
                schedule: vec![desired.resource_id().as_str().to_owned()],
                stale_topology_snapshot: Default::default(),
            };
            let action_id = {
                let mut locked = repository.acquire_exclusive().unwrap();
                locked
                    .commit_candidate(PersistedState::from_parts(initial, None).unwrap())
                    .unwrap();
                let id = locked
                    .begin_resource_actions_with_graph(
                        desired_hash(),
                        &[PlannedResourceAction::from(action)],
                        graph,
                    )
                    .unwrap()
                    .remove(0);
                locked.mark_running(&id).unwrap();
                locked.mark_without_known(&id, terminal).unwrap();
                id
            };
            let uncertain = repository.load().unwrap();
            assert_eq!(
                uncertain.known().topology().current_barriers(),
                std::slice::from_ref(&before)
            );
            assert_eq!(
                uncertain
                    .active_operation()
                    .unwrap()
                    .action(&action_id)
                    .unwrap()
                    .status(),
                terminal
            );
            let original = fs::read(workspace.state_file()).unwrap();
            let mut corrupted: serde_json::Value = serde_json::from_slice(&original).unwrap();
            corrupted["applied_lifecycle_topology"]["current"] = serde_json::json!([]);
            fs::write(
                workspace.state_file(),
                serde_json::to_vec(&corrupted).unwrap(),
            )
            .unwrap();
            assert!(repository.load().is_err());
            fs::write(workspace.state_file(), original).unwrap();
            let mut locked = repository.acquire_exclusive().unwrap();
            if terminal == ActionStatus::Failed {
                assert!(locked.commit_succeeded(&action_id).is_err());
                assert_eq!(
                    repository
                        .load()
                        .unwrap()
                        .known()
                        .topology()
                        .current_barriers(),
                    [before]
                );
                continue;
            }
            locked.commit_succeeded(&action_id).unwrap();
            let recovered = repository.load().unwrap();
            assert_eq!(recovered.known().topology().current_barriers(), [after]);
            assert_eq!(
                recovered
                    .active_operation()
                    .unwrap()
                    .action(&action_id)
                    .unwrap()
                    .status(),
                ActionStatus::Succeeded
            );
        }
    }

    #[test]
    fn uncertain_stale_action_recovers_exact_successor_reference_cleanup() {
        let workspace = TestStateDirectory::new();
        let repository = workspace.repository();
        let predecessor = ResolvedFileLink::new(
            FullyQualifiedResourceId::parse("base/a").unwrap(),
            ResolvedPath::new(workspace.root.join("store/a")).unwrap(),
            ResolvedPath::new(workspace.root.join("home/.a")).unwrap(),
        )
        .unwrap();
        let successor = ResolvedFileLink::new(
            FullyQualifiedResourceId::parse("base/b").unwrap(),
            ResolvedPath::new(workspace.root.join("store/b")).unwrap(),
            ResolvedPath::new(workspace.root.join("home/.b")).unwrap(),
        )
        .unwrap();
        let early = AppliedBarrier {
            id: "stage/base/early".to_owned(),
            after: Vec::new(),
            members: vec![predecessor.resource_id().clone()],
            origin: "stage",
        };
        let late = AppliedBarrier {
            id: "stage/base/late".to_owned(),
            after: vec![early.id.clone()],
            members: vec![successor.resource_id().clone()],
            origin: "stage",
        };
        let mut cleaned_late = late.clone();
        cleaned_late.after.clear();
        let initial = KnownState::new([
            KnownFileLink::from_resolved(&predecessor),
            KnownFileLink::from_resolved(&successor),
        ])
        .unwrap()
        .with_topology(
            AppliedLifecycleTopology::try_new(
                Vec::new(),
                Vec::new(),
                vec![early.clone(), late.clone()],
                Vec::new(),
            )
            .unwrap(),
        );
        let action = PlannedAction::remove_link(KnownFileLink::from_resolved(&predecessor));
        let graph = PlannedActionGraph {
            actions: vec![GraphAction {
                id: predecessor.resource_id().as_str().to_owned(),
                resource_id: predecessor.resource_id().clone(),
                role: ActionRole::StaleRemove,
                topology_authority: TopologyAuthority {
                    current_barriers: vec![early.clone(), late.clone()],
                    ..Default::default()
                },
                topology_delta: TopologyDelta {
                    remove_current_barriers: vec![early.clone()],
                    replace_current_barriers: vec![
                        TopologyBarrierReplacement::new(late.clone(), cleaned_late.clone())
                            .unwrap(),
                    ],
                    ..Default::default()
                },
            }],
            direct_edges: Vec::new(),
            barriers: Vec::new(),
            schedule: vec![predecessor.resource_id().as_str().to_owned()],
            stale_topology_snapshot: StaleTopologySnapshot {
                current_barriers: vec![early.clone(), late.clone()],
                ..Default::default()
            },
        };
        let action_id = {
            let mut locked = repository.acquire_exclusive().unwrap();
            locked
                .commit_candidate(PersistedState::from_parts(initial, None).unwrap())
                .unwrap();
            let id = locked
                .begin_resource_actions_with_graph(
                    desired_hash(),
                    &[PlannedResourceAction::from(action)],
                    graph,
                )
                .unwrap()
                .remove(0);
            locked.mark_running(&id).unwrap();
            locked
                .mark_without_known(&id, ActionStatus::Uncertain)
                .unwrap();
            id
        };
        let uncertain = repository.load().unwrap();
        assert_eq!(
            uncertain.known().topology().current_barriers(),
            [early, late]
        );
        assert!(
            uncertain
                .known()
                .get_variant(predecessor.resource_id())
                .is_some()
        );
        let mut locked = repository.acquire_exclusive().unwrap();
        locked.commit_succeeded(&action_id).unwrap();
        let recovered = repository.load().unwrap();
        assert_eq!(
            recovered.known().topology().current_barriers(),
            [cleaned_late]
        );
        assert!(
            recovered
                .known()
                .get_variant(predecessor.resource_id())
                .is_none()
        );
        assert_eq!(
            recovered
                .active_operation()
                .unwrap()
                .action(&action_id)
                .unwrap()
                .status(),
            ActionStatus::Succeeded
        );
    }

    #[test]
    fn copy_removal_record_round_trips_and_requires_the_exact_known_copy() {
        let workspace = TestStateDirectory::new();
        let repository = workspace.repository();
        let mut locked = repository.acquire_exclusive().unwrap();
        let desired = ResolvedFileCopy::new(
            FullyQualifiedResourceId::parse("base/config").unwrap(),
            ResolvedPath::new(workspace.root.join("store/config")).unwrap(),
            ResolvedPath::new(workspace.root.join("home/.config")).unwrap(),
            ContentFingerprint::parse(format!("sha256:{}", "b".repeat(64))).unwrap(),
        )
        .unwrap();
        let create = PlannedResourceAction::FileCopy(PlannedFileCopyAction::Create {
            desired: desired.clone(),
        });
        let create_id = locked
            .begin_resource_actions(desired_hash(), &[create])
            .unwrap()[0]
            .clone();
        locked.mark_running(&create_id).unwrap();
        locked.commit_succeeded(&create_id).unwrap();
        locked.close_finished_operation().unwrap();

        let removal = PlannedResourceAction::FileCopy(PlannedFileCopyAction::Remove {
            previous: crate::domain::known::KnownFileCopy::from_resolved(&desired),
        });
        let removal_id = locked
            .begin_resource_actions(desired_hash(), &[removal])
            .unwrap()[0]
            .clone();

        let state = repository.load().unwrap();
        let action = state
            .active_operation()
            .unwrap()
            .action(&removal_id)
            .unwrap();
        assert_eq!(action.kind(), ActionKind::RemoveCopy);
        assert!(action.temporary_path().is_none());
        assert!(action.copy_removal_facts().is_some());

        locked.mark_running(&removal_id).unwrap();
        locked
            .mark_without_known(&removal_id, ActionStatus::Failed)
            .unwrap();
        locked.close_finished_operation().unwrap();
        let forget = PlannedResourceAction::FileCopy(PlannedFileCopyAction::ForgetMissing {
            previous: crate::domain::known::KnownFileCopy::from_resolved(&desired),
        });
        let forget_id = locked
            .begin_resource_actions(desired_hash(), &[forget])
            .unwrap()[0]
            .clone();
        let state = repository.load().unwrap();
        let action = state
            .active_operation()
            .unwrap()
            .action(&forget_id)
            .unwrap();
        assert_eq!(action.kind(), ActionKind::ForgetMissing);
        assert!(matches!(
            action.precondition(),
            TargetCondition::Missing { .. }
        ));
        assert!(action.temporary_path().is_none());
    }

    #[test]
    fn succeeded_copy_removals_reject_a_retained_known_copy() {
        let desired = ResolvedFileCopy::new(
            FullyQualifiedResourceId::parse("base/config").unwrap(),
            path("loadout-state-store", "config"),
            path("loadout-state-home", ".config"),
            ContentFingerprint::parse(format!("sha256:{}", "b".repeat(64))).unwrap(),
        )
        .unwrap();
        let known = KnownFileCopy::from_resolved(&desired);

        for action in [
            PlannedFileCopyAction::Remove {
                previous: known.clone(),
            },
            PlannedFileCopyAction::ForgetMissing {
                previous: known.clone(),
            },
        ] {
            let action_id = ActionId::parse("a1").unwrap();
            let recorded = RecordedAction::copy_removal(&action).unwrap();
            let mut operation = OperationRecord::from_actions(
                OperationId::parse("operation").unwrap(),
                desired_hash(),
                [(action_id.clone(), recorded)],
            )
            .unwrap();
            operation.mark_running(&action_id).unwrap();
            operation.mark_succeeded(&action_id).unwrap();

            assert!(matches!(
                validate_succeeded_actions(&KnownState::new([known.clone()]).unwrap(), &operation),
                Err(StateDecodeError::SucceededActionKnownMismatch { .. })
            ));
        }
    }

    #[test]
    fn multi_replacement_records_unique_siblings_and_rejects_aliased_recovery_paths() {
        let workspace = TestStateDirectory::new();
        let repository = workspace.repository();
        let mut locked = repository.acquire_exclusive().unwrap();
        let home = workspace.root.join("home");
        fs::create_dir(&home).unwrap();
        let previous = (0..3)
            .map(|index| {
                ResolvedFileLink::new(
                    FullyQualifiedResourceId::parse(&format!("base/r{index}")).unwrap(),
                    ResolvedPath::new(workspace.root.join("old-source")).unwrap(),
                    ResolvedPath::new(home.join(format!("target{index}"))).unwrap(),
                )
                .unwrap()
            })
            .collect::<Vec<_>>();
        let creates = previous
            .iter()
            .cloned()
            .map(PlannedAction::create_link)
            .collect::<Vec<_>>();
        let ids = locked.begin_actions(desired_hash(), &creates).unwrap();
        for id in &ids {
            locked.mark_running(id).unwrap();
            locked.commit_succeeded(id).unwrap();
        }
        locked.close_finished_operation().unwrap();
        let replacements = previous
            .iter()
            .take(2)
            .map(|old| {
                PlannedAction::replace_link(
                    ResolvedFileLink::new(
                        old.resource_id().clone(),
                        ResolvedPath::new(workspace.root.join("new-source")).unwrap(),
                        old.target_path().clone(),
                    )
                    .unwrap(),
                    KnownFileLink::from_resolved(old),
                )
                .unwrap()
            })
            .collect::<Vec<_>>();
        let ids = locked.begin_actions(desired_hash(), &replacements).unwrap();
        let state = repository.load().unwrap();
        let operation = state.active_operation().unwrap();
        let paths = operation
            .actions()
            .map(|(_, action)| action.replacement_facts().unwrap().temporary_path().clone())
            .collect::<BTreeSet<_>>();
        assert_eq!(paths.len(), 2);
        assert!(
            paths
                .iter()
                .all(|path| path.as_ref().parent() == Some(home.as_path()))
        );
        assert_eq!(fs::read_dir(&home).unwrap().count(), 0);
        let original = fs::read(workspace.state_file()).unwrap();
        let mut document: serde_json::Value = serde_json::from_slice(&original).unwrap();
        let shared =
            document["active_operation"]["actions"][ids[0].as_str()]["temporary_path"].clone();
        document["active_operation"]["actions"][ids[1].as_str()]["temporary_path"] = shared;
        fs::write(
            workspace.state_file(),
            serde_json::to_vec(&document).unwrap(),
        )
        .unwrap();
        assert!(repository.load().is_err());
        let mut document: serde_json::Value = serde_json::from_slice(&original).unwrap();
        document["active_operation"]["actions"][ids[0].as_str()]["temporary_path"] =
            serde_json::Value::String(
                previous[1]
                    .target_path()
                    .as_ref()
                    .to_str()
                    .unwrap()
                    .to_owned(),
            );
        fs::write(
            workspace.state_file(),
            serde_json::to_vec(&document).unwrap(),
        )
        .unwrap();
        assert!(repository.load().is_err());
        // A temporary may not alias an unrelated Known target either.
        let mut document: serde_json::Value = serde_json::from_slice(&original).unwrap();
        document["active_operation"]["actions"][ids[0].as_str()]["temporary_path"] =
            serde_json::Value::String(
                previous[2]
                    .target_path()
                    .as_ref()
                    .to_str()
                    .unwrap()
                    .to_owned(),
            );
        fs::write(
            workspace.state_file(),
            serde_json::to_vec(&document).unwrap(),
        )
        .unwrap();
        assert!(repository.load().is_err());
    }

    #[test]
    fn multi_action_progress_is_atomic_and_ids_do_not_define_execution_order() {
        let workspace = TestStateDirectory::new();
        let repository = workspace.repository();
        let mut locked = repository.acquire_exclusive().unwrap();
        let actions = (0..12)
            .map(|index| {
                PlannedAction::create_link(
                    ResolvedFileLink::new(
                        FullyQualifiedResourceId::parse(&format!("base/r{index}")).unwrap(),
                        path("loadout-state-store", "source"),
                        path("loadout-state-home", &format!("target-{index}")),
                    )
                    .unwrap(),
                )
            })
            .collect::<Vec<_>>();
        let ids = locked.begin_actions(desired_hash(), &actions).unwrap();
        let persisted = repository.load().unwrap();
        assert_eq!(persisted.active_operation().unwrap().actions().len(), 12);
        for (id, action) in ids.iter().zip(&actions) {
            let recorded = persisted.active_operation().unwrap().action(id).unwrap();
            assert_eq!(recorded.resource_id(), action.resource_id());
            assert_eq!(recorded.status(), ActionStatus::Pending);
        }
        locked.mark_running(&ids[0]).unwrap();
        locked.commit_succeeded(&ids[0]).unwrap();
        locked.mark_running(&ids[1]).unwrap();
        locked.fail_next_commit_at(CommitStage::ReplaceState);
        assert!(locked.commit_succeeded(&ids[1]).is_err());
        let persisted = repository.load().unwrap();
        assert_eq!(persisted.known().resources().len(), 1);
        assert_eq!(active_status(&persisted, &ids[0]), ActionStatus::Succeeded);
        assert_eq!(active_status(&persisted, &ids[1]), ActionStatus::Running);
        assert_eq!(active_status(&persisted, &ids[2]), ActionStatus::Pending);
        assert!(locked.close_finished_operation().is_err());
    }

    #[test]
    fn missing_state_loads_empty_without_creating_control_files() {
        let directory = TestStateDirectory::new();
        let repository = directory.repository();

        let state = repository.load().unwrap();

        assert_eq!(state, PersistedState::empty());
        assert!(!directory.state_directory().exists());
    }

    #[test]
    fn state_schema_rejects_corrupt_unknown_and_noncanonical_control_data() {
        let directory = TestStateDirectory::new();
        fs::create_dir(directory.state_directory()).unwrap();
        let repository = directory.repository();

        for json in [
            b"not JSON".as_slice(),
            br#"{"schema_version":2,"resources":{},"active_operation":null}"#,
            br#"{"schema_version":1,"resources":{},"active_operation":null,"extra":true}"#,
            br#"{"schema_version":1,"resources":{"base/git":{"definition_hash":"sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","file_link":{"source_path":"/tmp/source","target_path":"/tmp/./target","link_target":"/tmp/source"}}},"active_operation":null}"#,
        ] {
            fs::write(directory.state_file(), json).unwrap();
            assert!(repository.load().is_err(), "{json:?} must be rejected");
        }
    }

    #[test]
    fn exclusive_lock_is_nonblocking_and_released_with_its_session() {
        let directory = TestStateDirectory::new();
        let repository = directory.repository();
        let first = repository.acquire_exclusive().unwrap();

        assert!(matches!(
            repository.acquire_exclusive(),
            Err(StateRepositoryError::LockContended { .. })
        ));
        drop(first);

        repository.acquire_exclusive().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn state_write_preflight_rejects_a_read_only_state_directory_before_progress_is_recorded() {
        use std::os::unix::fs::PermissionsExt;

        let directory = TestStateDirectory::new();
        let repository = directory.repository();
        drop(repository.acquire_exclusive().unwrap());
        fs::set_permissions(
            directory.state_directory(),
            fs::Permissions::from_mode(0o555),
        )
        .unwrap();

        let mut locked = repository.acquire_exclusive().unwrap();
        let result = locked.preflight_writable();
        fs::set_permissions(
            directory.state_directory(),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();

        assert!(matches!(
            result,
            Err(StateRepositoryError::StateWritePreflight { .. })
        ));
        assert!(locked.state().active_operation().is_none());
        assert!(!directory.state_file().exists());
    }

    #[test]
    fn operation_progress_writes_pending_then_running_then_known_and_succeeded() {
        let directory = TestStateDirectory::new();
        let repository = directory.repository();
        let mut locked = repository.acquire_exclusive().unwrap();
        let action_id = locked
            .begin_create_operation(desired_hash(), &create_action())
            .unwrap();

        assert_eq!(
            active_status(locked.state(), &action_id),
            ActionStatus::Pending
        );
        assert!(locked.state().known().resources().next().is_none());
        assert_eq!(
            active_status(&repository.load().unwrap(), &action_id),
            ActionStatus::Pending
        );
        let pending_json: serde_json::Value =
            serde_json::from_slice(&fs::read(directory.state_file()).unwrap()).unwrap();
        let recorded = &pending_json["active_operation"]["actions"]["a1"];
        assert_eq!(recorded["kind"], "create_link");
        assert_eq!(recorded["resource_id"], "base/git");
        assert_eq!(recorded["precondition"]["target"], "missing");
        assert_eq!(recorded["postcondition"]["target"], "expected_link");
        assert_eq!(recorded["status"], "pending");

        locked.mark_running(&action_id).unwrap();
        assert_eq!(
            active_status(locked.state(), &action_id),
            ActionStatus::Running
        );
        assert!(locked.state().known().resources().next().is_none());

        locked.commit_create_succeeded(&action_id).unwrap();
        assert_eq!(
            active_status(locked.state(), &action_id),
            ActionStatus::Succeeded
        );
        assert_eq!(locked.state().known().resources().len(), 1);

        locked.close_finished_operation().unwrap();
        assert!(locked.state().active_operation().is_none());

        let json: serde_json::Value =
            serde_json::from_slice(&fs::read(directory.state_file()).unwrap()).unwrap();
        assert_eq!(
            json["schema_version"],
            crate::schema_generation::CURRENT_MANAGED_GENERATION
        );
        assert!(
            json["resources"]["base/git"]["definition_hash"]
                .as_str()
                .unwrap()
                .starts_with("sha256:")
        );
    }

    #[test]
    fn stale_action_progress_keeps_known_until_its_verified_succeeded_commit() {
        for (kind, expected_precondition) in [
            (ActionKind::RemoveLink, "expected_link"),
            (ActionKind::ForgetMissing, "missing"),
        ] {
            let directory = TestStateDirectory::new();
            let repository = directory.repository();
            let mut locked = repository.acquire_exclusive().unwrap();

            let create_id = locked
                .begin_create_operation(desired_hash(), &create_action())
                .unwrap();
            locked.mark_running(&create_id).unwrap();
            locked.commit_create_succeeded(&create_id).unwrap();
            locked.close_finished_operation().unwrap();

            let action_id = locked
                .begin_operation(desired_hash(), &stale_action(kind))
                .unwrap();
            let pending_json: serde_json::Value =
                serde_json::from_slice(&fs::read(directory.state_file()).unwrap()).unwrap();
            let recorded = &pending_json["active_operation"]["actions"]["a1"];
            assert_eq!(
                recorded["kind"],
                match kind {
                    ActionKind::RemoveLink => "remove_link",
                    ActionKind::ForgetMissing => "forget_missing",
                    _ => unreachable!(),
                }
            );
            assert_eq!(recorded["precondition"]["target"], expected_precondition);
            assert_eq!(recorded["postcondition"]["target"], "missing");
            assert_eq!(
                active_status(locked.state(), &action_id),
                ActionStatus::Pending
            );
            assert_eq!(locked.state().known().resources().len(), 1);

            locked.mark_running(&action_id).unwrap();
            assert_eq!(locked.state().known().resources().len(), 1);
            locked.commit_succeeded(&action_id).unwrap();
            assert_eq!(
                active_status(locked.state(), &action_id),
                ActionStatus::Succeeded
            );
            assert!(locked.state().known().resources().next().is_none());
            locked.close_finished_operation().unwrap();
            assert!(locked.state().active_operation().is_none());
        }
    }

    #[test]
    fn ownership_handoff_persists_old_and_new_identity_facts_and_commits_them_together() {
        for (source, expects_temporary) in [("git/config", false), ("git/replacement", true)] {
            let directory = TestStateDirectory::new();
            let repository = directory.repository();
            let mut locked = repository.acquire_exclusive().unwrap();

            let create_id = locked
                .begin_create_operation(desired_hash(), &create_action())
                .unwrap();
            locked.mark_running(&create_id).unwrap();
            locked.commit_create_succeeded(&create_id).unwrap();
            locked.close_finished_operation().unwrap();

            let action_id = locked
                .begin_operation(desired_hash(), &replace_ownership_action(source))
                .unwrap();
            let pending: serde_json::Value =
                serde_json::from_slice(&fs::read(directory.state_file()).unwrap()).unwrap();
            let action = &pending["active_operation"]["actions"]["a1"];
            assert_eq!(action["kind"], "replace_ownership");
            assert_eq!(action["old_resource_id"], "base/git");
            assert_eq!(action["resource_id"], "base/git-renamed");
            assert_eq!(action["temporary_path"].is_null(), !expects_temporary);

            locked.mark_running(&action_id).unwrap();
            drop(locked);
            let loaded = repository.load().unwrap();
            let recorded = loaded
                .active_operation()
                .unwrap()
                .action(&action_id)
                .unwrap();
            assert_eq!(recorded.status(), ActionStatus::Running);
            assert_eq!(
                recorded.replaced_resource_id().unwrap().as_str(),
                "base/git"
            );
            assert_eq!(recorded.replacement_facts().is_some(), expects_temporary);

            let mut locked = repository.acquire_exclusive().unwrap();
            locked.commit_succeeded(&action_id).unwrap();
            assert!(
                locked
                    .state()
                    .known()
                    .get(&FullyQualifiedResourceId::parse("base/git").unwrap())
                    .is_none()
            );
            assert!(
                locked
                    .state()
                    .known()
                    .get(&FullyQualifiedResourceId::parse("base/git-renamed").unwrap())
                    .is_some()
            );
            locked.close_finished_operation().unwrap();
        }
    }

    #[test]
    fn unfinished_ownership_handoff_with_an_existing_destination_is_rejected_as_corrupt_state() {
        let directory = TestStateDirectory::new();
        let repository = directory.repository();
        let mut locked = repository.acquire_exclusive().unwrap();
        let create_id = locked
            .begin_create_operation(desired_hash(), &create_action())
            .unwrap();
        locked.mark_running(&create_id).unwrap();
        locked.commit_create_succeeded(&create_id).unwrap();
        locked.close_finished_operation().unwrap();
        let action_id = locked
            .begin_operation(desired_hash(), &replace_ownership_action("git/config"))
            .unwrap();
        locked.mark_running(&action_id).unwrap();
        drop(locked);

        let mut document: serde_json::Value =
            serde_json::from_slice(&fs::read(directory.state_file()).unwrap()).unwrap();
        let destination = ResolvedFileLink::new(
            FullyQualifiedResourceId::parse("base/git-renamed").unwrap(),
            path("loadout-state-store", "git/other"),
            path("loadout-state-home", ".other"),
        )
        .unwrap();
        document["resources"]["base/git-renamed"] = serde_json::json!({
            "definition_hash": definition_hash(&destination).unwrap().as_str(),
            "effect": {
                "kind": "file_link",
                "source_path": destination.source_path().as_ref(),
                "target_path": destination.target_path().as_ref(),
                "link_target": destination.link_target().as_path().as_ref(),
            }
        });
        fs::write(
            directory.state_file(),
            serde_json::to_vec(&document).unwrap(),
        )
        .unwrap();

        assert!(matches!(
            repository.load(),
            Err(StateRepositoryError::InvalidState {
                source: StateDecodeError::ActiveActionKnownMismatch { .. },
                ..
            })
        ));
    }

    #[test]
    fn relocation_persists_both_target_facts_and_updates_known_only_after_success() {
        let directory = TestStateDirectory::new();
        let repository = directory.repository();
        let mut locked = repository.acquire_exclusive().unwrap();
        let create_id = locked
            .begin_create_operation(desired_hash(), &create_action())
            .unwrap();
        locked.mark_running(&create_id).unwrap();
        locked.commit_create_succeeded(&create_id).unwrap();
        locked.close_finished_operation().unwrap();

        let action_id = locked
            .begin_operation(desired_hash(), &relocate_action())
            .unwrap();
        let pending: serde_json::Value =
            serde_json::from_slice(&fs::read(directory.state_file()).unwrap()).unwrap();
        let action = &pending["active_operation"]["actions"]["a1"];
        assert_eq!(action["kind"], "relocate_link");
        assert_eq!(
            action["old_target_path"].as_str(),
            path("loadout-state-home", ".gitconfig").as_ref().to_str()
        );
        assert_eq!(
            action["target_path"].as_str(),
            path("loadout-state-home", ".config/gitconfig")
                .as_ref()
                .to_str()
        );
        assert_eq!(action["precondition"]["target"], "expected_link");
        assert_eq!(action["postcondition"]["target"], "expected_link");

        locked.mark_running(&action_id).unwrap();
        drop(locked);
        let loaded = repository.load().unwrap();
        let facts = loaded
            .active_operation()
            .unwrap()
            .action(&action_id)
            .unwrap()
            .relocation_facts()
            .unwrap();
        assert_eq!(
            facts.old_target_path(),
            &path("loadout-state-home", ".gitconfig")
        );
        assert_eq!(
            facts.new_target_path(),
            &path("loadout-state-home", ".config/gitconfig")
        );

        let mut locked = repository.acquire_exclusive().unwrap();
        locked.commit_succeeded(&action_id).unwrap();
        let known = locked
            .state()
            .known()
            .get(&FullyQualifiedResourceId::parse("base/git").unwrap())
            .unwrap();
        assert_eq!(
            known.target_path(),
            &path("loadout-state-home", ".config/gitconfig")
        );
    }

    #[test]
    fn active_stale_action_without_its_required_known_fact_is_rejected_as_corrupt_state() {
        for kind in [ActionKind::RemoveLink, ActionKind::ForgetMissing] {
            let directory = TestStateDirectory::new();
            let repository = directory.repository();
            let mut locked = repository.acquire_exclusive().unwrap();

            let create_id = locked
                .begin_create_operation(desired_hash(), &create_action())
                .unwrap();
            locked.mark_running(&create_id).unwrap();
            locked.commit_create_succeeded(&create_id).unwrap();
            locked.close_finished_operation().unwrap();
            let action_id = locked
                .begin_operation(desired_hash(), &stale_action(kind))
                .unwrap();
            locked.mark_running(&action_id).unwrap();
            drop(locked);

            let mut document: serde_json::Value =
                serde_json::from_slice(&fs::read(directory.state_file()).unwrap()).unwrap();
            document["resources"] = serde_json::json!({});
            fs::write(
                directory.state_file(),
                serde_json::to_vec(&document).unwrap(),
            )
            .unwrap();

            assert!(matches!(
                repository.load(),
                Err(StateRepositoryError::InvalidState {
                    source: StateDecodeError::ActiveActionKnownMismatch { .. },
                    ..
                })
            ));
        }
    }

    #[test]
    fn unfinished_replace_link_without_its_exact_old_known_fact_is_rejected_as_corrupt_state() {
        for status in [
            ActionStatus::Pending,
            ActionStatus::Running,
            ActionStatus::Failed,
            ActionStatus::Skipped,
            ActionStatus::Uncertain,
        ] {
            let directory = TestStateDirectory::new();
            let repository = directory.repository();
            let mut locked = repository.acquire_exclusive().unwrap();
            let create_id = locked
                .begin_create_operation(desired_hash(), &create_action())
                .unwrap();
            locked.mark_running(&create_id).unwrap();
            locked.commit_create_succeeded(&create_id).unwrap();
            locked.close_finished_operation().unwrap();

            let action_id = locked
                .begin_operation(desired_hash(), &replace_action())
                .unwrap();
            match status {
                ActionStatus::Pending => {}
                ActionStatus::Running => locked.mark_running(&action_id).unwrap(),
                ActionStatus::Failed | ActionStatus::Uncertain => {
                    locked.mark_running(&action_id).unwrap();
                    locked.mark_without_known(&action_id, status).unwrap();
                }
                ActionStatus::Skipped => {
                    locked.mark_running(&action_id).unwrap();
                    locked
                        .mark_without_known(&action_id, ActionStatus::Failed)
                        .unwrap();
                }
                ActionStatus::Succeeded => unreachable!(),
            }
            drop(locked);

            let document: serde_json::Value =
                serde_json::from_slice(&fs::read(directory.state_file()).unwrap()).unwrap();
            for changed in [false, true] {
                let mut corrupt = document.clone();
                corrupt["resources"] = if changed {
                    let replacement = ResolvedFileLink::new(
                        FullyQualifiedResourceId::parse("base/git").unwrap(),
                        path("loadout-state-store", "git/other"),
                        path("loadout-state-home", ".gitconfig"),
                    )
                    .unwrap();
                    serde_json::json!({
                        "base/git": {
                            "definition_hash": definition_hash(&replacement).unwrap().as_str(),
                            "effect": {
                                "kind": "file_link",
                                "source_path": replacement.source_path().as_ref(),
                                "target_path": replacement.target_path().as_ref(),
                                "link_target": replacement.link_target().as_path().as_ref(),
                            }
                        }
                    })
                } else {
                    serde_json::json!({})
                };
                fs::write(
                    directory.state_file(),
                    serde_json::to_vec(&corrupt).unwrap(),
                )
                .unwrap();

                assert!(matches!(
                    repository.load(),
                    Err(StateRepositoryError::InvalidState {
                        source: StateDecodeError::ActiveActionKnownMismatch { .. },
                        ..
                    })
                ));
            }
        }
    }

    #[test]
    fn an_uncertain_result_never_updates_known_and_keeps_its_operation_open() {
        let directory = TestStateDirectory::new();
        let repository = directory.repository();
        let mut locked = repository.acquire_exclusive().unwrap();
        let action_id = locked
            .begin_create_operation(desired_hash(), &create_action())
            .unwrap();
        locked.mark_running(&action_id).unwrap();
        locked
            .mark_without_known(&action_id, ActionStatus::Uncertain)
            .unwrap();

        assert!(locked.state().known().resources().next().is_none());
        assert!(matches!(
            locked.close_finished_operation(),
            Err(StateRepositoryError::OperationNotCloseable)
        ));
    }

    #[test]
    fn create_success_upserts_a_known_identity_when_an_expected_link_was_missing() {
        let directory = TestStateDirectory::new();
        let repository = directory.repository();
        let mut locked = repository.acquire_exclusive().unwrap();

        let first = locked
            .begin_create_operation(desired_hash(), &create_action())
            .unwrap();
        locked.mark_running(&first).unwrap();
        locked.commit_create_succeeded(&first).unwrap();
        locked.close_finished_operation().unwrap();

        let recreated = locked
            .begin_create_operation(desired_hash(), &create_action_from("git/next"))
            .unwrap();
        locked.mark_running(&recreated).unwrap();
        locked.commit_create_succeeded(&recreated).unwrap();

        let known = locked
            .state()
            .known()
            .get(&FullyQualifiedResourceId::parse("base/git").unwrap())
            .unwrap();
        assert_eq!(
            known.source_path(),
            &path("loadout-state-store", "git/next")
        );
        assert_eq!(locked.state().known().resources().len(), 1);
    }

    #[test]
    fn a_succeeded_action_without_its_atomic_known_update_is_rejected_as_corrupt_state() {
        let directory = TestStateDirectory::new();
        let repository = directory.repository();
        let mut locked = repository.acquire_exclusive().unwrap();
        let action_id = locked
            .begin_create_operation(desired_hash(), &create_action())
            .unwrap();
        locked.mark_running(&action_id).unwrap();
        locked.commit_create_succeeded(&action_id).unwrap();

        let mut document: serde_json::Value =
            serde_json::from_slice(&fs::read(directory.state_file()).unwrap()).unwrap();
        document["resources"] = serde_json::json!({});
        fs::write(
            directory.state_file(),
            serde_json::to_vec(&document).unwrap(),
        )
        .unwrap();

        assert!(matches!(
            repository.load(),
            Err(StateRepositoryError::InvalidState {
                source: StateDecodeError::SucceededActionKnownMismatch { .. },
                ..
            })
        ));
    }

    #[test]
    fn pre_replacement_commit_failures_retain_the_previous_valid_state() {
        for stage in [
            CommitStage::CreateTemporary,
            CommitStage::WriteTemporary,
            CommitStage::FlushTemporary,
            CommitStage::ReopenAndValidate,
            CommitStage::ReplaceState,
        ] {
            let directory = TestStateDirectory::new();
            let repository = directory.repository();
            let mut locked = repository.acquire_exclusive().unwrap();
            let action_id = locked
                .begin_create_operation(desired_hash(), &create_action())
                .unwrap();
            let before = repository.load().unwrap();

            locked.fail_next_commit_at(stage);
            assert!(matches!(
                locked.mark_running(&action_id),
                Err(StateRepositoryError::Commit(CommitError::Injected { stage: actual })) if actual == stage
            ));

            assert_eq!(repository.load().unwrap(), before);
            // A failed commit deliberately leaves its temporary path alone: an external actor could have replaced it after creation, so the repository cannot prove that removing it is safe.
        }
    }

    #[test]
    fn directory_flush_failure_leaves_a_complete_replaced_state_not_partial_json() {
        let directory = TestStateDirectory::new();
        let repository = directory.repository();
        let mut locked = repository.acquire_exclusive().unwrap();
        let action_id = locked
            .begin_create_operation(desired_hash(), &create_action())
            .unwrap();

        locked.fail_next_commit_at(CommitStage::FlushDirectory);
        assert!(matches!(
            locked.mark_running(&action_id),
            Err(StateRepositoryError::Commit(CommitError::Injected {
                stage: CommitStage::FlushDirectory
            }))
        ));

        assert_eq!(
            active_status(locked.state(), &action_id),
            ActionStatus::Running
        );
        assert_eq!(
            active_status(&repository.load().unwrap(), &action_id),
            ActionStatus::Running
        );
    }
}
