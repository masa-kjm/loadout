//! Safe machine-local runtime configuration selection.

use std::{
    fmt,
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use crate::{
    declaration::runtime_config::{RuntimeConfig, TaskObserveApproval},
    domain::paths::ResolvedPath,
    filesystem::{EntryIdentity, runtime},
};

static NEXT_TEMPORARY_ID: AtomicU64 = AtomicU64::new(0);

/// The checked, but not yet published, runtime selection update.
#[derive(Debug)]
pub(crate) struct UsePreparation {
    destination: PathBuf,
    prior: Option<String>,
    prior_document: Option<String>,
    candidate: Option<String>,
    approvals: Vec<TaskObserveApproval>,
    approval_update: bool,
}

impl UsePreparation {
    pub(crate) fn destination(&self) -> &Path {
        &self.destination
    }

    pub(crate) fn prior(&self) -> Option<&str> {
        self.prior.as_deref()
    }

    pub(crate) fn selected_path(&self) -> &str {
        self.candidate
            .as_deref()
            .expect("config use always has a selected path")
    }
}

/// Failure to inspect or publish a runtime selection.
#[derive(Debug)]
pub(crate) enum ConfigUseError {
    Invalid {
        path: PathBuf,
        message: String,
    },
    Collision {
        path: PathBuf,
    },
    #[allow(dead_code)]
    // Constructed only on platforms without a documented publication primitive.
    UnsupportedPlatform,
    Io {
        action: &'static str,
        path: PathBuf,
        source: io::Error,
    },
    InvalidPublished {
        path: PathBuf,
        message: String,
    },
}

impl ConfigUseError {
    pub(crate) fn exit_code(&self) -> u8 {
        match self {
            Self::Invalid { .. } | Self::Collision { .. } | Self::UnsupportedPlatform => 2,
            Self::Io { .. } | Self::InvalidPublished { .. } => 1,
        }
    }
}

impl fmt::Display for ConfigUseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid { path, message } => write!(formatter, "invalid runtime configuration path {}: {message}", path.display()),
            Self::Collision { path } => write!(formatter, "runtime configuration appeared during publication: {}", path.display()),
            Self::UnsupportedPlatform => formatter.write_str("config use requires an atomic runtime-configuration publication primitive on this platform"),
            Self::Io { action, path, source } => write!(formatter, "cannot {action} {}: {source}", path.display()),
            Self::InvalidPublished { path, message } => write!(formatter, "published runtime configuration is invalid at {}: {message}", path.display()),
        }
    }
}

impl std::error::Error for ConfigUseError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// Validates the selected runtime destination and prepares a complete replacement document.
pub(crate) fn prepare(
    destination: PathBuf,
    selected: &ResolvedPath,
) -> Result<UsePreparation, ConfigUseError> {
    let parent = destination.parent().ok_or_else(|| {
        invalid(
            &destination,
            "runtime configuration has no parent directory",
        )
    })?;
    inspect_existing_parent_prefix(parent)?;
    inspect_destination(&destination)?;
    let (prior, prior_document, approvals) = match runtime::read(&destination)
        .map_err(|source| io_error("read existing runtime configuration", &destination, source))?
    {
        Some(document) => {
            let runtime = RuntimeConfig::parse(&document)
                .map_err(|source| invalid(&destination, source.to_string()))?;
            (
                runtime.config_path().map(str::to_owned),
                Some(document),
                runtime.approvals().to_vec(),
            )
        }
        None => (None, None, Vec::new()),
    };
    let candidate = selected.to_string();
    RuntimeConfig::selected_config_with_approvals(&candidate, &approvals)
        .map_err(|source| invalid(&destination, source.to_string()))?;
    Ok(UsePreparation {
        destination,
        prior,
        prior_document,
        candidate: Some(candidate),
        approvals,
        approval_update: false,
    })
}

/// Prepares a permanent observation grant without changing the selected environment.
pub(crate) fn prepare_approvals(
    destination: PathBuf,
    grants: &[TaskObserveApproval],
) -> Result<UsePreparation, ConfigUseError> {
    let parent = destination.parent().ok_or_else(|| {
        invalid(
            &destination,
            "runtime configuration has no parent directory",
        )
    })?;
    inspect_existing_parent_prefix(parent)?;
    inspect_destination(&destination)?;
    let (prior, prior_document, existing) = match runtime::read(&destination)
        .map_err(|source| io_error("read existing runtime configuration", &destination, source))?
    {
        Some(document) => {
            let runtime = RuntimeConfig::parse(&document)
                .map_err(|source| invalid(&destination, source.to_string()))?;
            (
                runtime.config_path().map(str::to_owned),
                Some(document),
                runtime.approvals().to_vec(),
            )
        }
        None => (None, None, Vec::new()),
    };
    let mut approvals = existing;
    for grant in grants {
        if !approvals.contains(grant) {
            approvals.push(grant.clone());
        }
    }
    approvals.sort();
    let candidate = prior.clone();
    RuntimeConfig::with_approvals(candidate.as_deref(), &approvals)
        .map_err(|source| invalid(&destination, source.to_string()))?;
    Ok(UsePreparation {
        destination,
        prior,
        prior_document,
        candidate,
        approvals,
        approval_update: true,
    })
}

/// Publishes a prepared selection after confirmation.
pub(crate) fn publish(preparation: &UsePreparation) -> Result<(), ConfigUseError> {
    publish_with(
        preparation,
        publish_without_replacement,
        publish_replacement,
        || Ok(()),
        |parent| {
            #[cfg(all(test, unix))]
            if preparation.approval_update && FAIL_APPROVAL_SYNC.with(|fault| fault.replace(false))
            {
                return Err(io_error(
                    "flush runtime configuration parent",
                    parent,
                    io::Error::other("injected approval sync EIO"),
                ));
            }
            sync_parent(parent)
        },
    )
}

#[cfg(all(test, unix))]
thread_local! {
    static FAIL_APPROVAL_SYNC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static FAIL_MARKER_SYNC: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(all(test, unix))]
pub(crate) fn fail_next_approval_sync_for_test() {
    FAIL_APPROVAL_SYNC.with(|fault| assert!(!fault.replace(true)));
}

#[cfg(all(test, unix))]
pub(crate) fn fail_next_marker_sync_for_test(before_error: impl FnOnce() + 'static) {
    FAIL_MARKER_SYNC.with(|fault| assert!(fault.replace(Some(Box::new(before_error))).is_none()));
}

fn publish_with<F, G, H, S>(
    preparation: &UsePreparation,
    publish_absent: F,
    publish_existing: G,
    after_publication: H,
    flush_parent: S,
) -> Result<(), ConfigUseError>
where
    F: FnOnce(&Path, &Path) -> Result<(), ConfigUseError>,
    G: FnOnce(&Path, &Path) -> Result<(), ConfigUseError>,
    H: FnOnce() -> Result<(), ConfigUseError>,
    S: FnOnce(&Path) -> Result<(), ConfigUseError>,
{
    let destination = preparation.destination();
    let parent = destination
        .parent()
        .expect("prepared destination has a parent");
    ensure_safe_parent(parent)?;
    let mut publication = runtime::Publication::begin(destination)
        .map_err(|source| io_error("begin runtime publication", destination, source))?;
    sync_parent(parent)?;

    let candidate =
        RuntimeConfig::with_approvals(preparation.candidate.as_deref(), &preparation.approvals)
            .map_err(|source| invalid(destination, source.to_string()))?;
    recheck_destination(preparation)?;
    let parent_identity = preparation
        .approval_update
        .then(|| EntryIdentity::from_path(parent))
        .transpose()
        .map_err(|source| io_error("identify runtime parent", parent, source))?;
    let (temporary, candidate_identity) = create_temporary(
        parent,
        &candidate,
        preparation.candidate.as_deref(),
        preparation.approval_update,
    )?;
    let mut rollback = parent_identity
        .map(|parent_identity| {
            ApprovalRollback::prepare(
                parent,
                parent_identity,
                &temporary,
                candidate_identity.expect("approval temporary has identity"),
                preparation,
            )
        })
        .transpose()?;
    if rollback.is_some() {
        sync_parent(parent)?;
    }
    ensure_safe_parent(parent)?;
    verify_temporary(&temporary, preparation.candidate.as_deref())?;
    recheck_destination(preparation)?;
    if let Some(rollback) = &rollback {
        if !rollback.parent_identity.matches_path(parent) {
            return Err(invalid(
                destination,
                "runtime parent changed before approval publication",
            ));
        }
        check_owned_document(&temporary, &rollback.candidate_identity, &candidate)?;
        if let Some(previous) = &preparation.prior_document {
            rollback.check_backup(previous)?;
            let (_, identity) = rollback.backup.as_ref().expect("prior file retained");
            check_owned_document(destination, identity, previous)?;
        }
    }
    publication
        .verify()
        .map_err(|source| io_error("verify runtime publication marker", destination, source))?;
    if preparation.prior_document.is_some() {
        publish_existing(&temporary, destination)?;
    } else {
        publish_absent(&temporary, destination)?;
    }

    let verify = || {
        validate_published_exact(preparation)?;
        publication
            .verify()
            .map_err(|source| io_error("verify runtime publication marker", destination, source))?;
        if let Some(rollback) = &rollback {
            rollback.check_candidate(destination, &candidate)?;
        }
        Ok(())
    };
    let result = after_publication()
        .and_then(|()| verify())
        .and_then(|()| flush_parent(parent))
        .and_then(|()| verify())
        .and_then(|()| {
            publication.remove_marker().map_err(|source| {
                if rollback.is_none() {
                    publication.retain();
                }
                io_error("finish runtime publication", destination, source)
            })?;
            sync_marker_removal(&publication).map_err(|source| {
                io_error(
                    "synchronize runtime publication marker removal",
                    parent,
                    source,
                )
            })?;
            publication.release_pending().map_err(|source| {
                io_error("release pending runtime publication", destination, source)
            })
        });
    if let Err(error) = result {
        if let Some(rollback) = &mut rollback {
            let Err(restore) = rollback.restore(preparation, &candidate) else {
                return Err(error);
            };
            let backup = rollback
                .backup
                .as_ref()
                .map_or_else(String::new, |(backup, _)| {
                    format!("; prior file backup path {}", backup.display())
                });
            rollback.keep_backup = true;
            publication.retain();
            return Err(ConfigUseError::InvalidPublished {
                path: destination.to_owned(),
                message: format!("{error}; approval rollback failed: {restore}{backup}"),
            });
        }
        return Err(error);
    }

    Ok(())
}

fn sync_marker_removal(publication: &runtime::Publication) -> io::Result<()> {
    #[cfg(all(test, unix))]
    if let Some(before_error) = FAIL_MARKER_SYNC.with(|fault| fault.take()) {
        before_error();
        return Err(io::Error::from_raw_os_error(libc::EIO));
    }
    publication.sync_parent()
}

struct ApprovalRollback {
    parent: PathBuf,
    parent_identity: EntryIdentity,
    temporary: PathBuf,
    candidate_identity: EntryIdentity,
    backup: Option<(PathBuf, EntryIdentity)>,
    keep_backup: bool,
}

impl ApprovalRollback {
    fn prepare(
        parent: &Path,
        parent_identity: EntryIdentity,
        temporary: &Path,
        candidate_identity: EntryIdentity,
        preparation: &UsePreparation,
    ) -> Result<Self, ConfigUseError> {
        let mut rollback = Self {
            parent: parent.to_owned(),
            parent_identity,
            temporary: temporary.to_owned(),
            candidate_identity,
            backup: None,
            keep_backup: false,
        };
        if let Some(previous) = &preparation.prior_document {
            let destination = preparation.destination();
            let prior = EntryIdentity::from_path(destination).map_err(|source| {
                io_error("identify prior runtime configuration", destination, source)
            })?;
            for _ in 0..128 {
                let backup = temporary_path(parent);
                match fs::hard_link(destination, &backup) {
                    Ok(()) => {
                        rollback.backup = Some((backup, prior));
                        rollback.check_backup(previous)?;
                        return Ok(rollback);
                    }
                    Err(source) if source.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(source) => {
                        return Err(io_error(
                            "retain prior runtime configuration",
                            destination,
                            source,
                        ));
                    }
                }
            }
            return Err(invalid(
                destination,
                "runtime backup name collision limit reached",
            ));
        }
        Ok(rollback)
    }

    fn check_backup(&self, expected: &str) -> Result<(), ConfigUseError> {
        let (path, identity) = self.backup.as_ref().expect("prior file retained");
        check_owned_document(path, identity, expected)
    }

    fn check_candidate(&self, path: &Path, candidate: &str) -> Result<(), ConfigUseError> {
        if !self.parent_identity.matches_path(&self.parent) {
            return Err(invalid(path, "runtime parent changed"));
        }
        check_owned_document(path, &self.candidate_identity, candidate)
    }

    fn restore(
        &mut self,
        preparation: &UsePreparation,
        candidate: &str,
    ) -> Result<(), ConfigUseError> {
        verify_existing_safe_parent(&self.parent)?;
        let destination = preparation.destination();
        self.check_candidate(destination, candidate)?;
        if let Some(previous) = &preparation.prior_document {
            self.check_backup(previous)?;
            let (path, identity) = self.backup.as_ref().expect("prior file retained");
            self.check_candidate(destination, candidate)?;
            publish_replacement(path, destination)?;
            let verified = check_owned_document(destination, identity, previous);
            self.backup = None;
            verified?;
        } else {
            fs::remove_file(destination).map_err(|source| {
                io_error("remove failed approval publication", destination, source)
            })?;
            if inspect_destination(destination)?.is_some() {
                return Err(invalid(
                    destination,
                    "runtime path is occupied after approval rollback",
                ));
            }
        }
        sync_parent(&self.parent)
    }
}

impl Drop for ApprovalRollback {
    fn drop(&mut self) {
        if !self.parent_identity.matches_path(&self.parent)
            || verify_existing_safe_parent(&self.parent).is_err()
        {
            return;
        }
        if self.candidate_identity.matches_path(&self.temporary) {
            let _ = fs::remove_file(&self.temporary);
        }
        if !self.keep_backup
            && let Some((path, identity)) = &self.backup
            && identity.matches_path(path)
        {
            let _ = fs::remove_file(path);
        }
    }
}

fn check_owned_document(
    path: &Path,
    identity: &EntryIdentity,
    expected: &str,
) -> Result<(), ConfigUseError> {
    if !identity.matches_path(path) {
        return Err(invalid(path, "runtime file identity changed"));
    }
    let actual = fs::read_to_string(path)
        .map_err(|source| io_error("recheck runtime file", path, source))?;
    if actual != expected || !identity.matches_path(path) {
        return Err(invalid(path, "runtime file changed"));
    }
    Ok(())
}

fn verify_temporary(path: &Path, selected: Option<&str>) -> Result<(), ConfigUseError> {
    validate_published(path, selected).map_err(|error| match error {
        ConfigUseError::InvalidPublished { path, message } => ConfigUseError::Io {
            action: "recheck runtime configuration temporary",
            path,
            source: io::Error::other(message),
        },
        other => other,
    })
}

fn recheck_destination(preparation: &UsePreparation) -> Result<(), ConfigUseError> {
    match (
        &preparation.prior_document,
        inspect_destination(preparation.destination())?,
    ) {
        (None, None) => Ok(()),
        (Some(expected), Some(())) => {
            let observed = fs::read_to_string(preparation.destination()).map_err(|source| {
                io_error(
                    "re-read runtime configuration before publication",
                    preparation.destination(),
                    source,
                )
            })?;
            if &observed == expected {
                Ok(())
            } else {
                Err(invalid(
                    preparation.destination(),
                    "runtime configuration changed before publication",
                ))
            }
        }
        _ => Err(invalid(
            preparation.destination(),
            "runtime configuration changed before publication",
        )),
    }
}

fn inspect_existing_parent_prefix(parent: &Path) -> Result<(), ConfigUseError> {
    for component in absolute_prefixes(parent)? {
        match fs::symlink_metadata(&component) {
            Ok(metadata) => validate_directory(&component, metadata)?,
            Err(source) if source.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(source) => {
                return Err(io_error(
                    "inspect runtime configuration parent",
                    &component,
                    source,
                ));
            }
        }
    }
    Ok(())
}

fn ensure_safe_parent(parent: &Path) -> Result<(), ConfigUseError> {
    let prefixes = absolute_prefixes(parent)?;
    for component in prefixes {
        match fs::symlink_metadata(&component) {
            Ok(metadata) => validate_directory(&component, metadata)?,
            Err(source) if source.kind() == io::ErrorKind::NotFound => {
                create_safe_directory(&component)?;
            }
            Err(source) => {
                return Err(io_error(
                    "inspect runtime configuration parent",
                    &component,
                    source,
                ));
            }
        }
    }
    Ok(())
}

fn absolute_prefixes(path: &Path) -> Result<Vec<PathBuf>, ConfigUseError> {
    if !path.is_absolute() {
        return Err(invalid(
            path,
            "runtime configuration parent is not absolute",
        ));
    }
    let mut prefixes = Vec::new();
    let mut current = PathBuf::new();
    for component in path.components() {
        current.push(component.as_os_str());
        if current.is_absolute() {
            prefixes.push(current.clone());
        }
    }
    Ok(prefixes)
}

fn create_safe_directory(path: &Path) -> Result<(), ConfigUseError> {
    match fs::create_dir(path) {
        Ok(()) => {}
        Err(source) if source.kind() == io::ErrorKind::AlreadyExists => {}
        Err(source) => {
            return Err(io_error(
                "create runtime configuration parent",
                path,
                source,
            ));
        }
    }
    let metadata = fs::symlink_metadata(path).map_err(|source| {
        io_error(
            "re-inspect created runtime configuration parent",
            path,
            source,
        )
    })?;
    validate_directory(path, metadata)
}

fn validate_directory(path: &Path, metadata: fs::Metadata) -> Result<(), ConfigUseError> {
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err(invalid(path, "expected a non-symlink directory"));
    }
    let canonical = fs::canonicalize(path).map_err(|source| {
        io_error(
            "verify runtime configuration parent association",
            path,
            source,
        )
    })?;
    let declared = ResolvedPath::from_platform_existing(path.to_owned())
        .map_err(|source| invalid(path, source.to_string()))?;
    let observed = ResolvedPath::from_platform_canonicalized(canonical)
        .map_err(|source| invalid(path, source.to_string()))?;
    if observed != declared {
        return Err(invalid(
            path,
            "parent is not associated with its declared path",
        ));
    }
    Ok(())
}

fn inspect_destination(path: &Path) -> Result<Option<()>, ConfigUseError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() && !metadata.file_type().is_symlink() => Ok(Some(())),
        Ok(_) => Err(invalid(
            path,
            "expected an absent or regular non-symlink file",
        )),
        Err(source) if source.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(io_error("inspect runtime configuration", path, source)),
    }
}

fn temporary_path(parent: &Path) -> PathBuf {
    parent.join(format!(
        ".loadout-use-{}-{}",
        std::process::id(),
        NEXT_TEMPORARY_ID.fetch_add(1, Ordering::Relaxed)
    ))
}

fn create_temporary(
    parent: &Path,
    contents: &str,
    selected: Option<&str>,
    identify: bool,
) -> Result<(PathBuf, Option<EntryIdentity>), ConfigUseError> {
    for _ in 0..128 {
        let path = temporary_path(parent);
        let result = (|| -> Result<Option<EntryIdentity>, ConfigUseError> {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
                .map_err(|source| {
                    io_error("create runtime configuration temporary", &path, source)
                })?;
            file.write_all(contents.as_bytes()).map_err(|source| {
                io_error("write runtime configuration temporary", &path, source)
            })?;
            file.sync_all().map_err(|source| {
                io_error("flush runtime configuration temporary", &path, source)
            })?;
            let identity = identify
                .then(|| EntryIdentity::from_file(&file))
                .transpose()
                .map_err(|source| io_error("identify approval temporary", &path, source))?;
            drop(file);
            validate_published(&path, selected)?;
            Ok(identity)
        })();
        match result {
            Ok(identity) => return Ok((path, identity)),
            Err(ConfigUseError::Io { source, .. })
                if source.kind() == io::ErrorKind::AlreadyExists =>
            {
                continue;
            }
            Err(error) => return Err(error),
        }
    }
    Err(ConfigUseError::Io {
        action: "allocate a unique runtime configuration temporary below",
        path: parent.to_owned(),
        source: io::Error::new(
            io::ErrorKind::AlreadyExists,
            "temporary name collision limit reached",
        ),
    })
}

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
fn publish_without_replacement(temporary: &Path, destination: &Path) -> Result<(), ConfigUseError> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};

    renameat_with(CWD, temporary, CWD, destination, RenameFlags::NOREPLACE)
        .map_err(|source| publication_error(destination, io::Error::from(source)))
}

#[cfg(windows)]
fn publish_without_replacement(temporary: &Path, destination: &Path) -> Result<(), ConfigUseError> {
    move_file(temporary, destination, 0)
}

#[cfg(not(any(target_os = "linux", target_vendor = "apple", windows)))]
fn publish_without_replacement(_: &Path, _: &Path) -> Result<(), ConfigUseError> {
    Err(ConfigUseError::UnsupportedPlatform)
}

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
fn publish_replacement(temporary: &Path, destination: &Path) -> Result<(), ConfigUseError> {
    fs::rename(temporary, destination)
        .map_err(|source| io_error("replace runtime configuration", destination, source))
}

#[cfg(windows)]
fn publish_replacement(temporary: &Path, destination: &Path) -> Result<(), ConfigUseError> {
    use windows_sys::Win32::Storage::FileSystem::MOVEFILE_REPLACE_EXISTING;
    move_file(temporary, destination, MOVEFILE_REPLACE_EXISTING)
}

#[cfg(not(any(target_os = "linux", target_vendor = "apple", windows)))]
fn publish_replacement(_: &Path, _: &Path) -> Result<(), ConfigUseError> {
    Err(ConfigUseError::UnsupportedPlatform)
}

#[cfg(windows)]
fn move_file(temporary: &Path, destination: &Path, flags: u32) -> Result<(), ConfigUseError> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::MoveFileExW;
    let temporary = temporary
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect::<Vec<_>>();
    let destination_wide = destination
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect::<Vec<_>>();
    // SAFETY: the paths are nul-terminated UTF-16 strings that remain valid for the call.
    if unsafe { MoveFileExW(temporary.as_ptr(), destination_wide.as_ptr(), flags) } == 0 {
        return Err(publication_error(destination, io::Error::last_os_error()));
    }
    Ok(())
}

fn publication_error(path: &Path, source: io::Error) -> ConfigUseError {
    if source.kind() == io::ErrorKind::AlreadyExists {
        ConfigUseError::Collision {
            path: path.to_owned(),
        }
    } else {
        io_error("publish runtime configuration", path, source)
    }
}

fn validate_published(path: &Path, selected: Option<&str>) -> Result<(), ConfigUseError> {
    let parent = path
        .parent()
        .ok_or_else(|| ConfigUseError::InvalidPublished {
            path: path.to_owned(),
            message: "runtime configuration has no parent directory".into(),
        })?;
    verify_existing_safe_parent(parent)?;
    inspect_destination(path)?.ok_or_else(|| ConfigUseError::InvalidPublished {
        path: path.to_owned(),
        message: "runtime configuration is absent".into(),
    })?;
    let yaml = fs::read_to_string(path)
        .map_err(|source| io_error("re-open runtime configuration", path, source))?;
    let runtime =
        RuntimeConfig::parse(&yaml).map_err(|source| ConfigUseError::InvalidPublished {
            path: path.to_owned(),
            message: source.to_string(),
        })?;
    if runtime.config_path() != selected {
        return Err(ConfigUseError::InvalidPublished {
            path: path.to_owned(),
            message: "config_path differs from the selected portable configuration".into(),
        });
    }
    Ok(())
}

fn validate_published_exact(preparation: &UsePreparation) -> Result<(), ConfigUseError> {
    validate_published(preparation.destination(), preparation.candidate.as_deref())?;
    let document = fs::read_to_string(preparation.destination()).map_err(|source| {
        io_error(
            "re-open runtime configuration",
            preparation.destination(),
            source,
        )
    })?;
    let runtime =
        RuntimeConfig::parse(&document).map_err(|source| ConfigUseError::InvalidPublished {
            path: preparation.destination().to_owned(),
            message: source.to_string(),
        })?;
    if runtime.approvals() != preparation.approvals {
        return Err(ConfigUseError::InvalidPublished {
            path: preparation.destination().to_owned(),
            message: "task approvals differ from the prepared publication".into(),
        });
    }
    Ok(())
}

/// Rechecks every declared parent without creating a missing component.
fn verify_existing_safe_parent(parent: &Path) -> Result<(), ConfigUseError> {
    for component in absolute_prefixes(parent)? {
        let metadata = match fs::symlink_metadata(&component) {
            Ok(metadata) => metadata,
            Err(source) if source.kind() == io::ErrorKind::NotFound => {
                return Err(ConfigUseError::InvalidPublished {
                    path: component,
                    message: "runtime configuration parent disappeared during publication".into(),
                });
            }
            Err(source) => {
                return Err(io_error(
                    "re-inspect runtime configuration parent after publication",
                    &component,
                    source,
                ));
            }
        };
        validate_directory(&component, metadata).map_err(|error| match error {
            ConfigUseError::Invalid { path, message } => {
                ConfigUseError::InvalidPublished { path, message }
            }
            other => other,
        })?;
    }
    Ok(())
}

fn sync_parent(path: &Path) -> Result<(), ConfigUseError> {
    sync_parent_directory(path)
        .map_err(|source| io_error("flush runtime configuration parent", path, source))
}

#[cfg(unix)]
fn sync_parent_directory(path: &Path) -> io::Result<()> {
    use std::fs::File;
    File::open(path)?.sync_all()
}

#[cfg(not(unix))]
fn sync_parent_directory(_: &Path) -> io::Result<()> {
    Ok(())
}

fn invalid(path: &Path, message: impl Into<String>) -> ConfigUseError {
    ConfigUseError::Invalid {
        path: path.to_owned(),
        message: message.into(),
    }
}

fn io_error(action: &'static str, path: &Path, source: io::Error) -> ConfigUseError {
    ConfigUseError::Io {
        action,
        path: path.to_owned(),
        source,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    static NEXT_TEST_ID: AtomicU64 = AtomicU64::new(0);

    struct Fixture {
        root: PathBuf,
        selected: ResolvedPath,
    }

    impl Fixture {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!(
                "loadout-config-use-test-{}-{}",
                std::process::id(),
                NEXT_TEST_ID.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&root).unwrap();
            let selected = ResolvedPath::new(root.join("portable/config.yaml")).unwrap();
            Self { root, selected }
        }

        fn preparation(&self, destination: &str) -> UsePreparation {
            prepare(self.root.join(destination), &self.selected).unwrap()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn test_io(path: &Path) -> ConfigUseError {
        io_error(
            "inject publication failure",
            path,
            io::Error::other("injected failure"),
        )
    }

    #[test]
    fn no_replace_collision_preserves_the_external_runtime_file() {
        let fixture = Fixture::new();
        let preparation = fixture.preparation("runtime/loadout.yaml");
        let destination = preparation.destination().to_owned();
        let result = publish_with(
            &preparation,
            |_, path| {
                fs::write(path, "external runtime file").unwrap();
                Err(ConfigUseError::Collision {
                    path: path.to_owned(),
                })
            },
            |_, _| unreachable!("the destination was absent"),
            || Ok(()),
            sync_parent,
        );

        assert!(matches!(result, Err(ConfigUseError::Collision { .. })));
        assert_eq!(
            fs::read_to_string(destination).unwrap(),
            "external runtime file"
        );
    }

    #[test]
    fn publication_failure_retains_created_parents_and_does_not_create_the_final_file() {
        let fixture = Fixture::new();
        let preparation = fixture.preparation("runtime/nested/loadout.yaml");
        let destination = preparation.destination().to_owned();
        let result = publish_with(
            &preparation,
            |_, path| Err(test_io(path)),
            |_, _| unreachable!("the destination was absent"),
            || Ok(()),
            sync_parent,
        );

        assert!(matches!(result, Err(ConfigUseError::Io { .. })));
        assert!(fixture.root.join("runtime").is_dir());
        assert!(fixture.root.join("runtime/nested").is_dir());
        assert!(fs::symlink_metadata(destination).is_err());
    }

    #[test]
    fn substituted_temporary_is_rejected_before_publication() {
        let fixture = Fixture::new();
        let parent = fixture.root.join("runtime");
        fs::create_dir(&parent).unwrap();
        let candidate = RuntimeConfig::selected_config(&fixture.selected.to_string()).unwrap();
        let (temporary, _) = create_temporary(
            &parent,
            &candidate,
            Some(&fixture.selected.to_string()),
            false,
        )
        .unwrap();
        fs::write(&temporary, "schema_version: 1\n").unwrap();

        assert!(matches!(
            verify_temporary(&temporary, Some(&fixture.selected.to_string())),
            Err(ConfigUseError::Io { .. })
        ));
        assert_eq!(
            fs::read_to_string(temporary).unwrap(),
            "schema_version: 1\n"
        );
    }

    #[test]
    fn post_publication_substitution_is_reported_and_the_observed_file_is_preserved() {
        let fixture = Fixture::new();
        let preparation = fixture.preparation("runtime/loadout.yaml");
        let destination = preparation.destination().to_owned();
        let result = publish_with(
            &preparation,
            |temporary, path| {
                fs::rename(temporary, path).map_err(|source| io_error("publish", path, source))
            },
            |_, _| unreachable!("the destination was absent"),
            || {
                fs::write(&destination, "schema_version: 1\n").unwrap();
                Ok(())
            },
            sync_parent,
        );

        assert!(matches!(
            result,
            Err(ConfigUseError::InvalidPublished { .. })
        ));
        assert_eq!(
            fs::read_to_string(destination).unwrap(),
            "schema_version: 1\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn post_publication_parent_substitution_is_not_reported_as_success() {
        use std::os::unix::fs::symlink;

        let fixture = Fixture::new();
        let preparation = fixture.preparation("runtime/loadout.yaml");
        let destination = preparation.destination().to_owned();
        let parent = destination.parent().unwrap().to_owned();
        let moved_parent = fixture.root.join("moved-runtime");
        let result = publish_with(
            &preparation,
            |temporary, path| {
                fs::rename(temporary, path).map_err(|source| io_error("publish", path, source))
            },
            |_, _| unreachable!("the destination was absent"),
            || {
                fs::rename(&parent, &moved_parent).unwrap();
                symlink(&moved_parent, &parent).unwrap();
                Ok(())
            },
            sync_parent,
        );

        assert!(matches!(
            result,
            Err(ConfigUseError::InvalidPublished { .. })
        ));
        assert!(
            fs::symlink_metadata(parent)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(moved_parent.join("loadout.yaml").is_file());
    }

    #[test]
    fn approval_sync_failure_restores_previous_file_or_absence() {
        for previous in [
            None,
            Some("# previous config\nschema_version: 1\nconfig_path: old.yaml\n"),
        ] {
            let fixture = Fixture::new();
            let parent = fixture.root.join("runtime");
            fs::create_dir(&parent).unwrap();
            let destination = parent.join("loadout.yaml");
            let identity = previous.map(|previous| {
                fs::write(&destination, previous).unwrap();
                EntryIdentity::from_path(&destination).unwrap()
            });
            let approval = TaskObserveApproval::new(
                fixture.selected.to_string(),
                "base/job".into(),
                format!("sha256:{}", "0".repeat(64)),
            )
            .unwrap();
            let preparation = prepare_approvals(destination.clone(), &[approval]).unwrap();
            let result = publish_with(
                &preparation,
                publish_without_replacement,
                publish_replacement,
                || Ok(()),
                |path| {
                    let document = fs::read_to_string(&destination).unwrap();
                    assert_eq!(
                        RuntimeConfig::parse(&document).unwrap().approvals().len(),
                        1
                    );
                    Err(io_error(
                        "flush runtime configuration parent",
                        path,
                        io::Error::other("injected EIO"),
                    ))
                },
            );
            assert!(
                matches!(result, Err(ConfigUseError::Io { source, .. }) if source.to_string() == "injected EIO")
            );
            if let Some(previous) = previous {
                assert!(identity.unwrap().matches_path(&destination));
                assert_eq!(fs::read_to_string(&destination).unwrap(), previous);
                assert!(
                    RuntimeConfig::parse(previous)
                        .unwrap()
                        .approvals()
                        .is_empty()
                );
            } else {
                assert!(!destination.exists());
            }
            assert_eq!(
                fs::read_dir(parent).unwrap().count(),
                usize::from(previous.is_some())
            );
        }
    }

    #[test]
    fn concurrent_readers_and_publishers_cannot_take_a_pending_approval() {
        let fixture = Fixture::new();
        let parent = fixture.root.join("runtime");
        fs::create_dir(&parent).unwrap();
        let destination = parent.join("loadout.yaml");
        let previous = "schema_version: 1\nconfig_path: old.yaml\n";
        fs::write(&destination, previous).unwrap();
        let first = TaskObserveApproval::new(
            fixture.selected.to_string(),
            "base/first".into(),
            format!("sha256:{}", "0".repeat(64)),
        )
        .unwrap();
        let second = TaskObserveApproval::new(
            fixture.selected.to_string(),
            "base/second".into(),
            format!("sha256:{}", "1".repeat(64)),
        )
        .unwrap();
        let publishing =
            prepare_approvals(destination.clone(), std::slice::from_ref(&first)).unwrap();
        let prepared_earlier =
            prepare_approvals(destination.clone(), std::slice::from_ref(&second)).unwrap();

        let result = publish_with(
            &publishing,
            publish_without_replacement,
            publish_replacement,
            || Ok(()),
            |path| {
                let candidate = fs::read_to_string(&destination).unwrap();
                assert_eq!(
                    RuntimeConfig::parse(&candidate).unwrap().approvals(),
                    &[first]
                );
                std::thread::scope(|scope| {
                    let reader = scope.spawn(|| runtime::read(&destination).unwrap_err().kind());
                    let other_writer = scope.spawn(|| {
                        let prepare = prepare_approvals(destination.clone(), std::slice::from_ref(&second));
                        assert!(matches!(prepare, Err(ConfigUseError::Io { source, .. }) if source.kind() == io::ErrorKind::WouldBlock));
                        let publish = publish(&prepared_earlier);
                        assert!(matches!(publish, Err(ConfigUseError::Io { source, .. }) if source.kind() == io::ErrorKind::WouldBlock));
                    });
                    assert_eq!(reader.join().unwrap(), io::ErrorKind::WouldBlock);
                    other_writer.join().unwrap();
                });
                assert_eq!(fs::read_to_string(&destination).unwrap(), candidate);
                Err(test_io(path))
            },
        );
        assert!(result.is_err());
        assert_eq!(
            runtime::read(&destination).unwrap().as_deref(),
            Some(previous)
        );
        let retry = prepare_approvals(destination.clone(), std::slice::from_ref(&second)).unwrap();
        publish(&retry).unwrap();
        let document = runtime::read(&destination).unwrap().unwrap();
        assert_eq!(
            RuntimeConfig::parse(&document).unwrap().approvals(),
            &[second]
        );
        assert_eq!(fs::read_dir(parent).unwrap().count(), 1);
    }

    #[test]
    fn approval_rollback_preserves_an_externally_replaced_destination() {
        let fixture = Fixture::new();
        let parent = fixture.root.join("runtime");
        fs::create_dir(&parent).unwrap();
        let destination = parent.join("loadout.yaml");
        let previous = "schema_version: 1\nconfig_path: old.yaml\n";
        fs::write(&destination, previous).unwrap();
        let preparation = prepare_approvals(destination.clone(), &[]).unwrap();
        let external = "schema_version: 1\nconfig_path: external.yaml\n";
        let result = publish_with(
            &preparation,
            publish_without_replacement,
            publish_replacement,
            || Ok(()),
            |path| {
                let replacement = parent.join("external.yaml");
                fs::write(&replacement, external).unwrap();
                publish_replacement(&replacement, &destination)?;
                Err(test_io(path))
            },
        );
        let error = result.unwrap_err().to_string();
        assert!(error.contains("approval rollback failed"), "{error}");
        assert_eq!(fs::read_to_string(&destination).unwrap(), external);
        assert_eq!(
            runtime::read(&destination).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        let backup = fs::read_dir(parent)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| {
                path != &destination
                    && path.file_name().unwrap() != ".loadout-runtime-publication"
                    && path.file_name().unwrap() != ".loadout-runtime-publication-pending"
            })
            .unwrap();
        assert_eq!(fs::read_to_string(backup).unwrap(), previous);
    }

    #[cfg(windows)]
    #[test]
    fn windows_publication_creates_and_replaces_a_runtime_file() {
        let fixture = Fixture::new();
        let first = fixture.preparation("runtime/loadout.yaml");
        publish(&first).unwrap();
        let second = prepare(first.destination().to_owned(), &fixture.selected).unwrap();

        publish(&second).unwrap();
        validate_published(second.destination(), Some(second.selected_path())).unwrap();
    }
}
