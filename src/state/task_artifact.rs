//! Immutable, role-scoped task execution material owned by the state directory.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::domain::ids::FullyQualifiedResourceId;
use crate::domain::paths::SourceRelativePath;
use crate::domain::task::{
    PinnedTaskFile, ResolvedTask, TaskApply, TaskExecution, TaskRemoval, TaskRun,
};
use crate::filesystem::{EntryIdentity, is_link_or_reparse_point};
use crate::resolver::{TaskSourceProof, TaskSourceRole};
use crate::state::task_record::{TaskArtifactManifestRecord, TaskExecutionRecord};

const FORMAT: &str = "loadout.task-artifact.v1";
const UPDATE_FORMAT: &str = "loadout.task-update-artifact.v1";
static NEXT_TEMPORARY: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ArtifactReference {
    pub(crate) hash: String,
    pub(crate) path: String,
}

#[derive(Debug)]
pub(crate) enum TaskArtifactError {
    Invalid(String),
    Io { path: PathBuf, source: io::Error },
}

impl fmt::Display for TaskArtifactError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(message) => write!(f, "invalid task artifact: {message}"),
            Self::Io { path, source } => {
                write!(f, "task artifact I/O at {}: {source}", path.display())
            }
        }
    }
}

impl std::error::Error for TaskArtifactError {}

#[derive(Clone, Debug)]
pub(crate) struct VerifiedTaskArtifact {
    root: PathBuf,
    manifest: Value,
    files: BTreeMap<(String, String), String>,
}

impl VerifiedTaskArtifact {
    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    pub(crate) fn manifest(&self) -> &Value {
        &self.manifest
    }

    /// The caller must reverify the bundle immediately before using the returned name.
    pub(crate) fn file_path(&self, role: TaskSourceRole, path: &str) -> Option<PathBuf> {
        self.files
            .contains_key(&(role_name(role).to_owned(), path.to_owned()))
            .then(|| self.root.join("files").join(role_name(role)).join(path))
    }
}

#[derive(Serialize)]
struct Manifest<'a> {
    format: &'static str,
    observe: &'a TaskExecution,
    apply: &'a TaskApply,
    removal: &'a TaskRemoval,
    files: Vec<ManifestFile>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct ManifestFile {
    role: String,
    path: String,
    hash: String,
}

pub(crate) fn publish_task_artifact(
    state_directory: &Path,
    task: &ResolvedTask,
    proofs: &[TaskSourceProof],
) -> Result<ArtifactReference, TaskArtifactError> {
    prepare_task_artifact(task, proofs)?.publish_with_directory_sync(
        state_directory,
        sync_directory,
        sync_directory,
    )
}

/// Exact artifact material prepared without writing to the state directory.
pub(crate) struct PreparedTaskArtifact {
    resource_id: FullyQualifiedResourceId,
    reference: ArtifactReference,
    manifest_bytes: Vec<u8>,
    contents: BTreeMap<(String, String), Vec<u8>>,
    format: &'static str,
}

pub(crate) fn prepare_task_artifact(
    task: &ResolvedTask,
    proofs: &[TaskSourceProof],
) -> Result<PreparedTaskArtifact, TaskArtifactError> {
    let expected = referenced_files(task)?;
    let contents = read_pinned_contents(&expected, proofs)?;

    let files = expected
        .iter()
        .map(|((role, path), hash)| ManifestFile {
            role: role.clone(),
            path: path.clone(),
            hash: hash.clone(),
        })
        .collect();
    let manifest_bytes = serde_json_canonicalizer::to_vec(&Manifest {
        format: FORMAT,
        observe: task.observe(),
        apply: task.apply(),
        removal: task.removal(),
        files,
    })
    .map_err(|error| invalid(format!("cannot serialize task manifest: {error}")))?;
    let hash = sha256(&manifest_bytes);
    let reference = reference_for(task.resource_id(), &hash)?;
    validate_manifest_executions(
        &serde_json::from_slice(&manifest_bytes)
            .map_err(|error| invalid(format!("cannot parse task manifest: {error}")))?,
    )?;
    Ok(PreparedTaskArtifact {
        resource_id: task.resource_id().clone(),
        reference,
        manifest_bytes,
        contents,
        format: FORMAT,
    })
}

pub(crate) fn prepare_task_update_artifact(
    resource_id: &FullyQualifiedResourceId,
    execution: &TaskExecution,
    proofs: &[TaskSourceProof],
) -> Result<PreparedTaskArtifact, TaskArtifactError> {
    let mut expected = BTreeMap::new();
    collect_execution_files(execution, TaskSourceRole::Update, &mut expected)?;
    let contents = read_pinned_contents(&expected, proofs)?;
    let files = expected
        .into_iter()
        .map(|((role, path), hash)| ManifestFile { role, path, hash })
        .collect::<Vec<_>>();
    let manifest = serde_json::json!({
        "format": UPDATE_FORMAT,
        "execution": execution,
        "files": files,
    });
    validate_update_manifest(&manifest)?;
    let manifest_bytes = serde_json_canonicalizer::to_vec(&manifest)
        .map_err(|error| invalid(format!("cannot serialize update manifest: {error}")))?;
    let reference = reference_for(resource_id, &sha256(&manifest_bytes))?;
    Ok(PreparedTaskArtifact {
        resource_id: resource_id.clone(),
        reference,
        manifest_bytes,
        contents,
        format: UPDATE_FORMAT,
    })
}

fn read_pinned_contents(
    expected: &BTreeMap<(String, String), String>,
    proofs: &[TaskSourceProof],
) -> Result<BTreeMap<(String, String), Vec<u8>>, TaskArtifactError> {
    let mut contents = BTreeMap::new();
    for proof in proofs {
        let key = (role_name(proof.role).to_owned(), proof.file.path.clone());
        if expected.get(&key) != Some(&proof.file.hash) {
            return Err(invalid("source proof does not match the task definition"));
        }
        let verified = proof
            .verified
            .reverify()
            .map_err(|error| invalid(format!("source proof changed: {error}")))?;
        let bytes = read_regular_file(verified.path().as_path())?;
        if sha256(&bytes) != proof.file.hash {
            return Err(invalid("source bytes changed after resolution"));
        }
        proof
            .verified
            .reverify()
            .map_err(|error| invalid(format!("source proof changed: {error}")))?;
        if let Some(previous) = contents.insert(key, bytes.clone())
            && previous != bytes
        {
            return Err(invalid("conflicting source proof bytes"));
        }
    }
    if contents.len() != expected.len() {
        return Err(invalid("task script source proof is missing"));
    }

    Ok(contents)
}

impl PreparedTaskArtifact {
    pub(crate) fn reference(&self) -> &ArtifactReference {
        &self.reference
    }

    pub(crate) fn manifest_bytes(&self) -> &[u8] {
        &self.manifest_bytes
    }

    pub(crate) fn publish(
        &self,
        state_directory: &Path,
    ) -> Result<ArtifactReference, TaskArtifactError> {
        #[cfg(not(windows))]
        let flush = sync_directory;
        #[cfg(windows)]
        let flush = |path: &Path| {
            crate::filesystem::tree::flush_ntfs_directory(path)
                .map_err(|source| io_error(path, source))
        };
        self.publish_with_directory_sync(state_directory, flush, flush)
    }

    fn publish_with_directory_sync(
        &self,
        state_directory: &Path,
        sync_staged: impl Fn(&Path) -> Result<(), TaskArtifactError>,
        sync_parent: impl Fn(&Path) -> Result<(), TaskArtifactError>,
    ) -> Result<ArtifactReference, TaskArtifactError> {
        let root = state_directory.join(&self.reference.path);
        let parent = root
            .parent()
            .ok_or_else(|| invalid("artifact parent is absent"))?;
        ensure_directory_path(state_directory, parent, true)?;
        let sync_ancestry = || {
            for ancestor in parent.ancestors() {
                sync_parent(ancestor)?;
                if ancestor == state_directory {
                    break;
                }
            }
            Ok(())
        };
        if fs::symlink_metadata(&root).is_ok() {
            verify_artifact(
                state_directory,
                &self.resource_id,
                &self.reference,
                Some(self.format),
            )?;
            // A previous publication may have stopped after a directory entry was installed.
            sync_ancestry()?;
            verify_artifact(
                state_directory,
                &self.resource_id,
                &self.reference,
                Some(self.format),
            )?;
            return Ok(self.reference.clone());
        }

        let temporary = unique_temporary(parent)?;
        fs::create_dir(&temporary).map_err(|source| io_error(&temporary, source))?;
        let temporary_identity =
            EntryIdentity::from_path(&temporary).map_err(|source| io_error(&temporary, source))?;
        let result = (|| {
            let files_root = temporary.join("files");
            fs::create_dir(&files_root).map_err(|source| io_error(&files_root, source))?;
            for ((role, path), bytes) in &self.contents {
                let destination = files_root.join(role).join(path);
                let directory = destination
                    .parent()
                    .ok_or_else(|| invalid("file parent is absent"))?;
                fs::create_dir_all(directory).map_err(|source| io_error(directory, source))?;
                write_file(&destination, bytes)?;
            }
            write_file(&temporary.join("manifest.json"), &self.manifest_bytes)?;
            sync_tree(&temporary, &sync_staged)?;
            verify_bundle(&temporary, &self.reference.hash, Some(self.format))?;
            publish_without_replacement(&temporary, &root)?;
            sync_ancestry()?;
            verify_artifact(
                state_directory,
                &self.resource_id,
                &self.reference,
                Some(self.format),
            )?;
            Ok(self.reference.clone())
        })();
        if result.is_err() && temporary_identity.matches_path(&temporary) {
            let _ = fs::remove_dir_all(&temporary);
        }
        result
    }
}

/// Owns a temporary bundle root outside the state repository.
pub(crate) struct DisposableTaskArtifacts {
    path: PathBuf,
    identity: EntryIdentity,
}

impl DisposableTaskArtifacts {
    pub(crate) fn new<'a>(
        excluded: impl IntoIterator<Item = &'a Path>,
    ) -> Result<Self, TaskArtifactError> {
        let temporary = std::env::temp_dir();
        let parent = fs::canonicalize(&temporary).map_err(|error| io_error(&temporary, error))?;
        if excluded.into_iter().any(|root| {
            parent.starts_with(root)
                || (fs::symlink_metadata(root).is_ok_and(|metadata| {
                    metadata.is_dir() && !is_link_or_reparse_point(&metadata)
                }) && fs::canonicalize(root).is_ok_and(|physical| parent.starts_with(physical)))
        }) {
            return Err(invalid("temporary directory overlaps a managed path"));
        }
        let builder = fs::DirBuilder::new();
        #[cfg(unix)]
        let builder = {
            use std::os::unix::fs::DirBuilderExt;
            let mut builder = builder;
            builder.mode(0o700);
            builder
        };
        for _ in 0..128 {
            let path = unique_temporary(&parent)?;
            match builder.create(&path) {
                Ok(()) => {
                    let identity =
                        EntryIdentity::from_path(&path).map_err(|error| io_error(&path, error))?;
                    return Ok(Self { path, identity });
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(io_error(&path, error)),
            }
        }
        Err(invalid("cannot create disposable task artifact directory"))
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for DisposableTaskArtifacts {
    fn drop(&mut self) {
        if self.identity.matches_path(&self.path) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

/// The caller supplies a newly created disposable directory outside managed state and target trees.
pub(crate) fn build_disposable_observe_artifact(
    disposable_directory: &Path,
    task: &ResolvedTask,
    proofs: &[TaskSourceProof],
) -> Result<VerifiedTaskArtifact, TaskArtifactError> {
    let reference = publish_task_artifact(disposable_directory, task, proofs)?;
    verify_task_artifact(disposable_directory, task.resource_id(), &reference)
}

pub(crate) fn verify_task_artifact(
    state_directory: &Path,
    resource_id: &FullyQualifiedResourceId,
    reference: &ArtifactReference,
) -> Result<VerifiedTaskArtifact, TaskArtifactError> {
    verify_artifact(state_directory, resource_id, reference, Some(FORMAT))
}

pub(crate) fn verify_task_update_artifact(
    state_directory: &Path,
    resource_id: &FullyQualifiedResourceId,
    reference: &ArtifactReference,
) -> Result<VerifiedTaskArtifact, TaskArtifactError> {
    verify_artifact(state_directory, resource_id, reference, Some(UPDATE_FORMAT))
}

fn verify_artifact(
    state_directory: &Path,
    resource_id: &FullyQualifiedResourceId,
    reference: &ArtifactReference,
    format: Option<&str>,
) -> Result<VerifiedTaskArtifact, TaskArtifactError> {
    let expected = reference_for(resource_id, &reference.hash)?;
    if &expected != reference {
        return Err(invalid(
            "artifact reference path does not match its resource ID and hash",
        ));
    }
    let root = state_directory.join(&reference.path);
    ensure_directory_path(state_directory, &root, false)?;
    verify_bundle(&root, &reference.hash, format)
}

/// This is called under the state lock; the callback rechecks Known and active-operation references.
pub(crate) fn collect_unreferenced_task_artifact(
    state_directory: &Path,
    resource_id: &FullyQualifiedResourceId,
    reference: &ArtifactReference,
    mut still_unreferenced: impl FnMut() -> Result<bool, TaskArtifactError>,
) -> Result<bool, TaskArtifactError> {
    if !still_unreferenced()? {
        return Ok(false);
    }
    let verified = verify_artifact(state_directory, resource_id, reference, None)?;
    if !still_unreferenced()? {
        return Ok(false);
    }
    let again = verify_artifact(state_directory, resource_id, reference, None)?;
    if verified.files != again.files || verified.manifest != again.manifest {
        return Err(invalid("artifact changed during garbage collection"));
    }
    let parent = again
        .root()
        .parent()
        .ok_or_else(|| invalid("artifact parent is absent"))?;
    let original_identity =
        EntryIdentity::from_path(again.root()).map_err(|source| io_error(again.root(), source))?;
    let quarantine = unique_temporary(parent)?;
    publish_without_replacement(again.root(), &quarantine)?;
    let moved_valid = original_identity.matches_path(&quarantine)
        && verify_bundle(&quarantine, &reference.hash, None).is_ok();
    let final_reference_check = still_unreferenced();
    if !moved_valid || !matches!(final_reference_check, Ok(true)) {
        publish_without_replacement(&quarantine, again.root())?;
        return if !moved_valid {
            Err(invalid("artifact changed during garbage collection"))
        } else {
            final_reference_check.map(|_| false)
        };
    }
    fs::remove_dir_all(&quarantine).map_err(|source| io_error(&quarantine, source))?;
    sync_directory(parent)?;
    Ok(true)
}

fn referenced_files(
    task: &ResolvedTask,
) -> Result<BTreeMap<(String, String), String>, TaskArtifactError> {
    let mut files = BTreeMap::new();
    collect_execution_files(task.observe(), TaskSourceRole::Observe, &mut files)?;
    collect_execution_files(&task.apply().execution, TaskSourceRole::Apply, &mut files)?;
    if let TaskRemoval::Remove { execution } = task.removal() {
        collect_execution_files(execution, TaskSourceRole::Remove, &mut files)?;
    }
    Ok(files)
}

fn collect_execution_files(
    execution: &TaskExecution,
    role: TaskSourceRole,
    files: &mut BTreeMap<(String, String), String>,
) -> Result<(), TaskArtifactError> {
    if let TaskRun::Script(script) = &execution.run {
        for file in std::iter::once(&script.source).chain(&script.helpers) {
            insert_pinned_file(files, role_name(role), file)?;
        }
    }
    Ok(())
}

fn insert_pinned_file(
    files: &mut BTreeMap<(String, String), String>,
    role: &str,
    file: &PinnedTaskFile,
) -> Result<(), TaskArtifactError> {
    SourceRelativePath::parse(&file.path).map_err(|_| invalid("invalid script source path"))?;
    validate_hash(&file.hash)?;
    let key = (role.to_owned(), file.path.clone());
    if let Some(previous) = files.insert(key, file.hash.clone())
        && previous != file.hash
    {
        return Err(invalid("same role and path have conflicting pinned hashes"));
    }
    Ok(())
}

fn verify_bundle(
    root: &Path,
    expected_hash: &str,
    expected_format: Option<&str>,
) -> Result<VerifiedTaskArtifact, TaskArtifactError> {
    check_kind(root, true)?;
    let manifest_path = root.join("manifest.json");
    let bytes = read_regular_file(&manifest_path)?;
    if sha256(&bytes) != expected_hash {
        return Err(invalid("manifest hash does not match artifact reference"));
    }
    let manifest: Value = serde_json::from_slice(&bytes)
        .map_err(|error| invalid(format!("invalid task manifest JSON: {error}")))?;
    let canonical = serde_json_canonicalizer::to_vec(&manifest)
        .map_err(|error| invalid(format!("invalid task manifest JCS: {error}")))?;
    if canonical != bytes {
        return Err(invalid(
            "manifest is not exact JCS or contains duplicate keys",
        ));
    }
    let format = manifest["format"].as_str();
    if expected_format.is_some() && format != expected_format {
        return Err(invalid("artifact has the wrong format for its reference"));
    }
    let mut declared = BTreeMap::new();
    match format {
        Some(FORMAT) => {
            let typed: TaskArtifactManifestRecord = serde_json::from_value(manifest.clone())
                .map_err(|error| invalid(format!("invalid typed task manifest: {error}")))?;
            typed
                .validate()
                .map_err(|error| invalid(format!("invalid task manifest contract: {error:?}")))?;
            validate_manifest_executions(&manifest)?;
            collect_value_files(&manifest["observe"], "observe", &mut declared)?;
            collect_value_files(&manifest["apply"]["execution"], "apply", &mut declared)?;
            if manifest["removal"]["kind"] == "remove" {
                collect_value_files(&manifest["removal"]["execution"], "remove", &mut declared)?;
            }
        }
        Some(UPDATE_FORMAT) => {
            validate_update_manifest(&manifest)?;
            collect_value_files(&manifest["execution"], "update", &mut declared)?;
        }
        _ => return Err(invalid("unsupported task artifact format")),
    }
    let entries = manifest["files"]
        .as_array()
        .ok_or_else(|| invalid("manifest files is not an array"))?;
    let mut files = BTreeMap::new();
    let mut previous: Option<(String, String)> = None;
    for entry in entries {
        let file: ManifestFile = serde_json::from_value(entry.clone())
            .map_err(|error| invalid(format!("invalid manifest file entry: {error}")))?;
        SourceRelativePath::parse(&file.path).map_err(|_| invalid("invalid manifest file path"))?;
        validate_hash(&file.hash)?;
        let key = (file.role, file.path);
        if previous.as_ref().is_some_and(|old| old >= &key) {
            return Err(invalid("manifest file entries are unsorted or repeated"));
        }
        previous = Some(key.clone());
        files.insert(key, file.hash);
    }
    if declared != files {
        return Err(invalid(
            "manifest files do not equal script and helper references",
        ));
    }
    let files_root = root.join("files");
    check_kind(&files_root, true)?;
    let mut expected_entries: BTreeMap<PathBuf, bool> = BTreeMap::new();
    expected_entries.insert(root.join("manifest.json"), false);
    expected_entries.insert(files_root.clone(), true);
    for (role, path) in files.keys() {
        let mut current = files_root.join(role);
        expected_entries.insert(current.clone(), true);
        let components =
            SourceRelativePath::parse(path).map_err(|_| invalid("invalid file path"))?;
        for (index, component) in components.components().iter().enumerate() {
            current.push(component);
            let is_dir = index + 1 != components.components().len();
            expected_entries.insert(current.clone(), is_dir);
        }
    }
    verify_exact_tree(root, &expected_entries)?;
    for ((role, path), hash) in &files {
        let file = files_root.join(role).join(path);
        let parent = file
            .parent()
            .ok_or_else(|| invalid("artifact file parent is absent"))?;
        ensure_directory_path(root, parent, false)?;
        let contents = read_regular_file(&file)?;
        if &sha256(&contents) != hash {
            return Err(invalid("artifact file bytes differ from manifest hash"));
        }
    }
    Ok(VerifiedTaskArtifact {
        root: root.to_path_buf(),
        manifest,
        files,
    })
}

fn validate_update_manifest(manifest: &Value) -> Result<(), TaskArtifactError> {
    let object = manifest
        .as_object()
        .ok_or_else(|| invalid("update manifest is not an object"))?;
    require_keys(
        object.keys().map(String::as_str),
        &["execution", "files", "format"],
    )?;
    let execution: TaskExecutionRecord = serde_json::from_value(manifest["execution"].clone())
        .map_err(|error| invalid(format!("invalid typed update execution: {error}")))?;
    execution
        .validate(false)
        .map_err(|error| invalid(format!("invalid update execution contract: {error:?}")))?;
    validate_execution(&manifest["execution"], false, false)
}

fn validate_manifest_executions(manifest: &Value) -> Result<(), TaskArtifactError> {
    validate_execution(&manifest["observe"], true, false)?;
    let apply = manifest["apply"]
        .as_object()
        .ok_or_else(|| invalid("apply is not an object"))?;
    if !apply.contains_key("execution")
        || apply
            .keys()
            .any(|key| key != "execution" && key != "capture")
    {
        return Err(invalid("apply has invalid fields"));
    }
    validate_execution(&manifest["apply"]["execution"], false, false)?;
    if let Some(capture) = apply.get("capture") {
        validate_capture(capture)?;
    }
    let removal = manifest["removal"]
        .as_object()
        .ok_or_else(|| invalid("removal is not an object"))?;
    match removal.get("kind").and_then(Value::as_str) {
        Some("persistent") => require_keys(removal.keys().map(String::as_str), &["kind"]),
        Some("remove") => {
            require_keys(removal.keys().map(String::as_str), &["execution", "kind"])?;
            validate_execution(&manifest["removal"]["execution"], false, true)
        }
        _ => Err(invalid("invalid removal mode")),
    }
}

fn validate_execution(
    value: &Value,
    observe: bool,
    allow_managed_data: bool,
) -> Result<(), TaskArtifactError> {
    let object = value
        .as_object()
        .ok_or_else(|| invalid("execution is not an object"))?;
    let allowed = [
        "inherit_env",
        "run",
        "stdin",
        "timeout_seconds",
        "working_directory",
    ];
    if ["inherit_env", "run", "stdin", "working_directory"]
        .iter()
        .any(|key| !object.contains_key(*key))
        || object.keys().any(|key| !allowed.contains(&key.as_str()))
    {
        return Err(invalid("execution has invalid fields"));
    }
    let working_directory = object["working_directory"]
        .as_str()
        .ok_or_else(|| invalid("working_directory is not a string"))?;
    if !Path::new(working_directory).is_absolute()
        || working_directory.contains("/../")
        || working_directory.ends_with("/..")
    {
        return Err(invalid("working_directory is not normalized absolute"));
    }
    let env = object["inherit_env"]
        .as_array()
        .ok_or_else(|| invalid("inherit_env is not an array"))?;
    let mut previous = None;
    for name in env {
        let name = name
            .as_str()
            .ok_or_else(|| invalid("inherit_env contains a non-string"))?;
        if !crate::state::task_record::valid_env_name(name)
            || previous.is_some_and(|old| old >= name)
        {
            return Err(invalid("inherit_env is invalid or unsorted"));
        }
        previous = Some(name);
    }
    let stdin = object["stdin"]
        .as_str()
        .ok_or_else(|| invalid("stdin is not a string"))?;
    if !["closed", "inherit"].contains(&stdin) || (observe && stdin != "closed") {
        return Err(invalid("invalid task stdin"));
    }
    if observe && !object.contains_key("timeout_seconds") {
        return Err(invalid("observe timeout is missing"));
    }
    if let Some(timeout) = object.get("timeout_seconds") {
        let timeout = timeout
            .as_u64()
            .ok_or_else(|| invalid("timeout is not an unsigned integer"))?;
        let upper = if observe { 3600 } else { 86400 };
        if timeout == 0 || timeout > upper {
            return Err(invalid("timeout is outside supported range"));
        }
    }
    let run = object["run"]
        .as_object()
        .ok_or_else(|| invalid("run is not an object"))?;
    if run.len() != 1
        || !["process", "shell", "script"].contains(&run.keys().next().unwrap().as_str())
    {
        return Err(invalid("run must have one supported form"));
    }
    if let Some(process) = run.get("process") {
        let process = process
            .as_object()
            .ok_or_else(|| invalid("process is not an object"))?;
        require_keys(
            process.keys().map(String::as_str),
            &["arguments", "executable"],
        )?;
        require_string(&process["executable"])?;
        validate_arguments(&process["arguments"], allow_managed_data)?;
    }
    if let Some(shell) = run.get("shell") {
        let shell = shell
            .as_object()
            .ok_or_else(|| invalid("shell is not an object"))?;
        require_keys(
            shell.keys().map(String::as_str),
            &["arguments", "command", "executable"],
        )?;
        require_string(&shell["executable"])?;
        require_string(&shell["command"])?;
        validate_string_array(&shell["arguments"])?;
    }
    if let Some(script) = run.get("script") {
        let script = script
            .as_object()
            .ok_or_else(|| invalid("script is not an object"))?;
        require_keys(
            script.keys().map(String::as_str),
            &["arguments", "helpers", "interpreter", "source"],
        )?;
        validate_arguments(&script["arguments"], allow_managed_data)?;
        let interpreter = script["interpreter"]
            .as_object()
            .ok_or_else(|| invalid("interpreter is not an object"))?;
        require_keys(
            interpreter.keys().map(String::as_str),
            &["arguments", "executable"],
        )?;
        require_string(&interpreter["executable"])?;
        validate_string_array(&interpreter["arguments"])?;
        let helpers = script["helpers"]
            .as_array()
            .ok_or_else(|| invalid("helpers is not an array"))?;
        let mut previous: Option<(&str, &str)> = None;
        for helper in helpers {
            let helper = helper
                .as_object()
                .ok_or_else(|| invalid("helper is not an object"))?;
            require_keys(helper.keys().map(String::as_str), &["hash", "path"])?;
            let path = helper["path"]
                .as_str()
                .ok_or_else(|| invalid("helper path is not a string"))?;
            let hash = helper["hash"]
                .as_str()
                .ok_or_else(|| invalid("helper hash is not a string"))?;
            if previous.is_some_and(|old| old >= (path, hash)) {
                return Err(invalid("helpers are unsorted or repeated"));
            }
            previous = Some((path, hash));
        }
    }
    Ok(())
}

fn validate_capture(value: &Value) -> Result<(), TaskArtifactError> {
    let fields = value
        .as_object()
        .ok_or_else(|| invalid("capture is not an object"))?;
    if fields.len() > 16 {
        return Err(invalid("capture field count is invalid"));
    }
    for (name, field) in fields {
        if name.is_empty() {
            return Err(invalid("capture name is empty"));
        }
        let field = field
            .as_object()
            .ok_or_else(|| invalid("capture field is not an object"))?;
        let kind = field
            .get("type")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid("capture type is absent"))?;
        match kind {
            "string" => require_keys(
                field.keys().map(String::as_str),
                &["max_bytes", "pointer", "secret", "source", "type"],
            )?,
            "integer" | "boolean" => require_keys(
                field.keys().map(String::as_str),
                &["pointer", "secret", "source", "type"],
            )?,
            _ => return Err(invalid("unsupported capture type")),
        }
        if field["source"] != "stdout_json" || field["secret"] != false {
            return Err(invalid("unsupported capture source or secret"));
        }
        let pointer = field["pointer"]
            .as_str()
            .ok_or_else(|| invalid("capture pointer is not a string"))?;
        if !crate::state::task_record::valid_json_pointer(pointer) {
            return Err(invalid("invalid capture JSON Pointer"));
        }
        if kind == "string" {
            let max = field["max_bytes"]
                .as_u64()
                .ok_or_else(|| invalid("capture max_bytes is not an unsigned integer"))?;
            if max == 0 || max > 1024 {
                return Err(invalid("capture max_bytes is outside supported range"));
            }
        }
    }
    Ok(())
}

fn require_string(value: &Value) -> Result<(), TaskArtifactError> {
    if value
        .as_str()
        .is_some_and(|text| !text.is_empty() && !text.contains('\0'))
    {
        Ok(())
    } else {
        Err(invalid("expected nonempty string"))
    }
}

fn validate_string_array(value: &Value) -> Result<(), TaskArtifactError> {
    let values = value
        .as_array()
        .ok_or_else(|| invalid("expected string array"))?;
    for value in values {
        if value.as_str().is_none() {
            return Err(invalid("expected string array"));
        }
    }
    Ok(())
}

fn validate_arguments(value: &Value, allow_managed_data: bool) -> Result<(), TaskArtifactError> {
    let arguments = value
        .as_array()
        .ok_or_else(|| invalid("arguments is not an array"))?;
    for argument in arguments {
        if argument.is_string() {
            continue;
        }
        let object = argument
            .as_object()
            .ok_or_else(|| invalid("invalid task argument"))?;
        require_keys(object.keys().map(String::as_str), &["managed_data"])?;
        require_string(&object["managed_data"])?;
        if !allow_managed_data {
            return Err(invalid("managed_data argument is allowed only for remove"));
        }
    }
    Ok(())
}

fn collect_value_files(
    execution: &Value,
    role: &str,
    files: &mut BTreeMap<(String, String), String>,
) -> Result<(), TaskArtifactError> {
    if let Some(script) = execution.get("run").and_then(|run| run.get("script")) {
        let script = script
            .as_object()
            .ok_or_else(|| invalid("script is not an object"))?;
        require_keys(
            script.keys().map(String::as_str),
            &["arguments", "helpers", "interpreter", "source"],
        )?;
        insert_value_file(&script["source"], role, files)?;
        let helpers = script["helpers"]
            .as_array()
            .ok_or_else(|| invalid("helpers is not an array"))?;
        for helper in helpers {
            insert_value_file(helper, role, files)?;
        }
    }
    Ok(())
}

fn insert_value_file(
    value: &Value,
    role: &str,
    files: &mut BTreeMap<(String, String), String>,
) -> Result<(), TaskArtifactError> {
    let object = value
        .as_object()
        .ok_or_else(|| invalid("pinned file is not an object"))?;
    require_keys(object.keys().map(String::as_str), &["hash", "path"])?;
    let path = object["path"]
        .as_str()
        .ok_or_else(|| invalid("pinned path is not a string"))?;
    let hash = object["hash"]
        .as_str()
        .ok_or_else(|| invalid("pinned hash is not a string"))?;
    insert_pinned_file(
        files,
        role,
        &PinnedTaskFile {
            path: path.to_owned(),
            hash: hash.to_owned(),
        },
    )
}

fn require_keys<'a>(
    actual: impl Iterator<Item = &'a str>,
    expected: &[&str],
) -> Result<(), TaskArtifactError> {
    let actual: BTreeSet<_> = actual.collect();
    if actual == expected.iter().copied().collect() {
        Ok(())
    } else {
        Err(invalid("object has missing or unknown fields"))
    }
}

fn verify_exact_tree(
    root: &Path,
    expected: &BTreeMap<PathBuf, bool>,
) -> Result<(), TaskArtifactError> {
    fn walk(directory: &Path, expected: &BTreeMap<PathBuf, bool>) -> Result<(), TaskArtifactError> {
        for entry in fs::read_dir(directory).map_err(|source| io_error(directory, source))? {
            let entry = entry.map_err(|source| io_error(directory, source))?;
            let path = entry.path();
            let is_dir = *expected
                .get(&path)
                .ok_or_else(|| invalid("artifact contains an undeclared entry"))?;
            check_kind(&path, is_dir)?;
            if is_dir {
                walk(&path, expected)?;
            }
        }
        Ok(())
    }
    walk(root, expected)?;
    for (path, is_dir) in expected {
        check_kind(path, *is_dir)?;
    }
    Ok(())
}

fn reference_for(
    id: &FullyQualifiedResourceId,
    hash: &str,
) -> Result<ArtifactReference, TaskArtifactError> {
    validate_hash(hash)?;
    FullyQualifiedResourceId::parse(id.as_str())
        .map_err(|_| invalid("invalid task resource ID"))?;
    Ok(ArtifactReference {
        hash: hash.to_owned(),
        path: format!("resources/{}/sha256-{}", id.as_str(), &hash[7..]),
    })
}

fn validate_hash(hash: &str) -> Result<(), TaskArtifactError> {
    if hash.len() != 71
        || !hash.starts_with("sha256:")
        || !hash[7..]
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(invalid(
            "expected sha256: followed by 64 lowercase hexadecimal digits",
        ));
    }
    Ok(())
}

fn sha256(bytes: &[u8]) -> String {
    format!("sha256:{:x}", Sha256::digest(bytes))
}

fn role_name(role: TaskSourceRole) -> &'static str {
    match role {
        TaskSourceRole::Observe => "observe",
        TaskSourceRole::Apply => "apply",
        TaskSourceRole::Remove => "remove",
        TaskSourceRole::Update => "update",
    }
}

fn ensure_directory_path(
    state: &Path,
    destination: &Path,
    create: bool,
) -> Result<(), TaskArtifactError> {
    check_kind(state, true)?;
    let relative = destination
        .strip_prefix(state)
        .map_err(|_| invalid("artifact is outside state directory"))?;
    let mut current = state.to_path_buf();
    for component in relative.components() {
        current.push(component);
        if create && fs::symlink_metadata(&current).is_err() {
            fs::create_dir(&current).map_err(|source| io_error(&current, source))?;
            sync_directory(
                current
                    .parent()
                    .ok_or_else(|| invalid("directory parent is absent"))?,
            )?;
        }
        check_kind(&current, true)?;
    }
    Ok(())
}

fn check_kind(path: &Path, directory: bool) -> Result<(), TaskArtifactError> {
    let metadata = fs::symlink_metadata(path).map_err(|source| io_error(path, source))?;
    if is_link_or_reparse_point(&metadata)
        || if directory {
            !metadata.is_dir()
        } else {
            !metadata.is_file()
        }
    {
        return Err(invalid(format!(
            "unsafe artifact entry: {}",
            path.display()
        )));
    }
    Ok(())
}

fn read_regular_file(path: &Path) -> Result<Vec<u8>, TaskArtifactError> {
    check_kind(path, false)?;
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let mut file = options
        .open(path)
        .map_err(|source| io_error(path, source))?;
    let identity = EntryIdentity::from_file(&file).map_err(|source| io_error(path, source))?;
    let metadata = file.metadata().map_err(|source| io_error(path, source))?;
    if !metadata.is_file() || !identity.matches_path(path) {
        return Err(invalid("artifact file identity changed before read"));
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|source| io_error(path, source))?;
    if !identity.matches_path(path) {
        return Err(invalid("artifact file identity changed during read"));
    }
    Ok(bytes)
}

fn write_file(path: &Path, bytes: &[u8]) -> Result<(), TaskArtifactError> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|source| io_error(path, source))?;
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(|source| io_error(path, source))
}

fn sync_tree(
    root: &Path,
    sync: &impl Fn(&Path) -> Result<(), TaskArtifactError>,
) -> Result<(), TaskArtifactError> {
    for entry in fs::read_dir(root).map_err(|source| io_error(root, source))? {
        let path = entry.map_err(|source| io_error(root, source))?.path();
        if fs::symlink_metadata(&path)
            .map_err(|source| io_error(&path, source))?
            .is_dir()
        {
            sync_tree(&path, sync)?;
        }
    }
    sync(root)
}

#[cfg(unix)]
fn sync_directory(path: &Path) -> Result<(), TaskArtifactError> {
    fs::File::open(path)
        .and_then(|file| file.sync_all())
        .map_err(|source| io_error(path, source))
}

#[cfg(not(unix))]
fn sync_directory(_: &Path) -> Result<(), TaskArtifactError> {
    Ok(())
}

fn unique_temporary(parent: &Path) -> Result<PathBuf, TaskArtifactError> {
    for _ in 0..128 {
        let number = NEXT_TEMPORARY.fetch_add(1, Ordering::Relaxed);
        let path = parent.join(format!(
            ".loadout-task-artifact-{}-{number}",
            std::process::id()
        ));
        if fs::symlink_metadata(&path).is_err() {
            return Ok(path);
        }
    }
    Err(invalid("cannot allocate a temporary artifact name"))
}

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
fn publish_without_replacement(
    temporary: &Path,
    final_path: &Path,
) -> Result<(), TaskArtifactError> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    renameat_with(CWD, temporary, CWD, final_path, RenameFlags::NOREPLACE)
        .map_err(|source| io_error(final_path, io::Error::from(source)))
}

#[cfg(windows)]
fn publish_without_replacement(
    temporary: &Path,
    final_path: &Path,
) -> Result<(), TaskArtifactError> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{MOVEFILE_WRITE_THROUGH, MoveFileExW};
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
    // SAFETY: both nul-terminated path buffers remain valid for this call.
    if unsafe {
        MoveFileExW(
            source.as_ptr(),
            destination.as_ptr(),
            MOVEFILE_WRITE_THROUGH,
        )
    } == 0
    {
        return Err(io_error(final_path, io::Error::last_os_error()));
    }
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_vendor = "apple", windows)))]
fn publish_without_replacement(_: &Path, _: &Path) -> Result<(), TaskArtifactError> {
    Err(invalid(
        "atomic no-replace publication is unavailable on this platform",
    ))
}

fn invalid(message: impl Into<String>) -> TaskArtifactError {
    TaskArtifactError::Invalid(message.into())
}
fn io_error(path: &Path, source: io::Error) -> TaskArtifactError {
    TaskArtifactError::Io {
        path: path.to_path_buf(),
        source,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::ids::{ProfileId, ResourceId};
    use crate::domain::task::{TaskInterpreter, TaskProcess, TaskScript, TaskStdin};
    use crate::inspection::source::{resolve_store_root, verify_regular_source};

    static NEXT_FIXTURE: AtomicU64 = AtomicU64::new(0);

    struct Fixture {
        root: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!(
                "loadout-task-artifact-test-{}-{}",
                std::process::id(),
                NEXT_FIXTURE.fetch_add(1, Ordering::Relaxed),
            ));
            fs::create_dir(&root).unwrap();
            Self { root }
        }

        fn state(&self) -> PathBuf {
            let state = self.root.join("state");
            fs::create_dir_all(&state).unwrap();
            state
        }

        fn id(&self) -> FullyQualifiedResourceId {
            FullyQualifiedResourceId::new(
                &ProfileId::parse("root").unwrap(),
                &ResourceId::parse("task").unwrap(),
            )
        }

        fn process_task(&self) -> ResolvedTask {
            let execution = TaskExecution {
                run: TaskRun::Process(TaskProcess {
                    executable: "/bin/true".into(),
                    arguments: Vec::new(),
                }),
                working_directory: self.root.to_str().unwrap().into(),
                inherit_env: Vec::new(),
                stdin: TaskStdin::Closed,
                timeout_seconds: Some(15),
            };
            let apply = TaskApply {
                execution: TaskExecution {
                    timeout_seconds: None,
                    ..execution.clone()
                },
                capture: None,
            };
            ResolvedTask::new(self.id(), None, execution, apply, TaskRemoval::Persistent)
        }

        fn script_task(&self) -> (ResolvedTask, Vec<TaskSourceProof>) {
            let store = self.root.join("store");
            fs::create_dir_all(store.join("bin")).unwrap();
            fs::write(store.join("bin/main.sh"), b"main bytes").unwrap();
            fs::write(store.join("bin/helper.sh"), b"helper bytes").unwrap();
            let source = PinnedTaskFile {
                path: "bin/main.sh".into(),
                hash: sha256(b"main bytes"),
            };
            let helper = PinnedTaskFile {
                path: "bin/helper.sh".into(),
                hash: sha256(b"helper bytes"),
            };
            let script = TaskRun::Script(TaskScript {
                source: source.clone(),
                helpers: vec![helper.clone()],
                interpreter: TaskInterpreter {
                    executable: "/bin/sh".into(),
                    arguments: Vec::new(),
                },
                arguments: Vec::new(),
            });
            let observe = TaskExecution {
                run: script,
                working_directory: self.root.to_str().unwrap().into(),
                inherit_env: Vec::new(),
                stdin: TaskStdin::Closed,
                timeout_seconds: Some(15),
            };
            let task = ResolvedTask::new(
                self.id(),
                None,
                observe,
                TaskApply {
                    execution: self.process_task().apply().execution.clone(),
                    capture: None,
                },
                TaskRemoval::Persistent,
            );
            let physical = resolve_store_root(&store).unwrap();
            let proofs = [source, helper]
                .into_iter()
                .map(|file| TaskSourceProof {
                    role: TaskSourceRole::Observe,
                    verified: verify_regular_source(
                        &physical,
                        &SourceRelativePath::parse(&file.path).unwrap(),
                    )
                    .unwrap(),
                    file,
                })
                .collect();
            (task, proofs)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.root).unwrap();
        }
    }

    #[test]
    fn process_only_bundle_has_exact_empty_files_directory_and_is_reusable() {
        let fixture = Fixture::new();
        let state = fixture.state();
        let task = fixture.process_task();
        let reference = publish_task_artifact(&state, &task, &[]).unwrap();
        let verified = verify_task_artifact(&state, task.resource_id(), &reference).unwrap();
        assert!(verified.root().join("files").is_dir());
        assert_eq!(
            fs::read_dir(verified.root().join("files")).unwrap().count(),
            0
        );
        assert_eq!(
            publish_task_artifact(&state, &task, &[]).unwrap(),
            reference
        );
        assert_eq!(fs::read_dir(verified.root()).unwrap().count(), 2);
    }

    #[test]
    fn retry_flushes_the_parent_of_a_bundle_left_after_rename() {
        let fixture = Fixture::new();
        let state = fixture.state();
        let task = fixture.process_task();
        let prepared = prepare_task_artifact(&task, &[]).unwrap();
        let root = state.join(&prepared.reference().path);
        let parent = root.parent().unwrap();
        assert!(!root.exists());
        let interrupted = prepared.publish_with_directory_sync(&state, sync_directory, |path| {
            assert_eq!(path, parent);
            Err(io_error(
                path,
                io::Error::other("injected post-rename flush failure"),
            ))
        });
        assert!(interrupted.is_err());
        assert!(root.is_dir());
        let failed_retry = prepared.publish_with_directory_sync(&state, sync_directory, |path| {
            assert_eq!(path, parent);
            Err(io_error(
                path,
                io::Error::other("injected retry flush failure"),
            ))
        });
        assert!(failed_retry.is_err());
        let flushed = std::cell::RefCell::new(Vec::new());
        let reference = prepared
            .publish_with_directory_sync(&state, sync_directory, |path| {
                flushed.borrow_mut().push(path.to_path_buf());
                sync_directory(path)
            })
            .unwrap();
        assert_eq!(reference, *prepared.reference());
        assert_eq!(
            flushed.into_inner(),
            [
                parent.to_owned(),
                state.join("resources/root"),
                state.join("resources"),
                state.clone()
            ]
        );
        verify_task_artifact(&state, task.resource_id(), &reference).unwrap();
    }

    #[test]
    fn script_and_helper_are_copied_by_role_and_survive_store_deletion() {
        let fixture = Fixture::new();
        let state = fixture.state();
        let (task, proofs) = fixture.script_task();
        let reference = publish_task_artifact(&state, &task, &proofs).unwrap();
        fs::remove_dir_all(fixture.root.join("store")).unwrap();
        let verified = verify_task_artifact(&state, task.resource_id(), &reference).unwrap();
        assert_eq!(
            fs::read(
                verified
                    .file_path(TaskSourceRole::Observe, "bin/main.sh")
                    .unwrap()
            )
            .unwrap(),
            b"main bytes"
        );
        assert_eq!(
            fs::read(
                verified
                    .file_path(TaskSourceRole::Observe, "bin/helper.sh")
                    .unwrap()
            )
            .unwrap(),
            b"helper bytes"
        );
        assert!(
            verified
                .file_path(TaskSourceRole::Apply, "bin/main.sh")
                .is_none()
        );
    }

    #[test]
    fn same_relative_name_can_retain_different_bytes_in_different_roles() {
        let fixture = Fixture::new();
        let state = fixture.state();
        let (task, mut proofs) = fixture.script_task();
        let apply_store = fixture.root.join("apply-store");
        fs::create_dir_all(apply_store.join("bin")).unwrap();
        fs::write(apply_store.join("bin/main.sh"), b"apply bytes").unwrap();
        let apply_file = PinnedTaskFile {
            path: "bin/main.sh".into(),
            hash: sha256(b"apply bytes"),
        };
        let physical = resolve_store_root(&apply_store).unwrap();
        proofs.push(TaskSourceProof {
            role: TaskSourceRole::Apply,
            verified: verify_regular_source(
                &physical,
                &SourceRelativePath::parse(&apply_file.path).unwrap(),
            )
            .unwrap(),
            file: apply_file.clone(),
        });
        let apply_run = TaskRun::Script(TaskScript {
            source: apply_file,
            helpers: Vec::new(),
            interpreter: TaskInterpreter {
                executable: "/bin/sh".into(),
                arguments: Vec::new(),
            },
            arguments: Vec::new(),
        });
        let mut apply = task.apply().clone();
        apply.execution.run = apply_run;
        let task = ResolvedTask::new(
            task.resource_id().clone(),
            None,
            task.observe().clone(),
            apply,
            TaskRemoval::Persistent,
        );
        let reference = publish_task_artifact(&state, &task, &proofs).unwrap();
        let verified = verify_task_artifact(&state, task.resource_id(), &reference).unwrap();
        assert_eq!(
            fs::read(
                verified
                    .file_path(TaskSourceRole::Observe, "bin/main.sh")
                    .unwrap()
            )
            .unwrap(),
            b"main bytes"
        );
        assert_eq!(
            fs::read(
                verified
                    .file_path(TaskSourceRole::Apply, "bin/main.sh")
                    .unwrap()
            )
            .unwrap(),
            b"apply bytes"
        );
    }

    #[test]
    fn update_script_bundle_is_prepared_read_only_and_verified_in_its_own_role() {
        let fixture = Fixture::new();
        let state = fixture.state();
        let (task, mut proofs) = fixture.script_task();
        for proof in &mut proofs {
            proof.role = TaskSourceRole::Update;
        }
        let id = task.resource_id();
        assert!(prepare_task_update_artifact(id, task.observe(), &proofs[..1]).is_err());
        let prepared = prepare_task_update_artifact(id, task.observe(), &proofs).unwrap();
        assert_eq!(fs::read_dir(&state).unwrap().count(), 0);
        let reference = prepared.publish(&state).unwrap();
        let bundle = verify_task_update_artifact(&state, id, &reference).unwrap();
        assert!(verify_task_artifact(&state, id, &reference).is_err());
        let helper = bundle
            .file_path(TaskSourceRole::Update, "bin/helper.sh")
            .unwrap();
        assert_eq!(fs::read(&helper).unwrap(), b"helper bytes");
        assert!(
            bundle
                .file_path(TaskSourceRole::Observe, "bin/helper.sh")
                .is_none()
        );
        fs::write(helper, b"changed").unwrap();
        assert!(verify_task_update_artifact(&state, id, &reference).is_err());
    }

    #[test]
    fn changed_source_is_rejected_before_artifact_publication() {
        let fixture = Fixture::new();
        let state = fixture.state();
        let (task, proofs) = fixture.script_task();
        fs::write(fixture.root.join("store/bin/main.sh"), b"changed").unwrap();
        assert!(publish_task_artifact(&state, &task, &proofs).is_err());
        assert_eq!(fs::read_dir(state).unwrap().count(), 0);
    }

    #[test]
    fn malformed_missing_and_extra_entries_are_rejected() {
        let fixture = Fixture::new();
        let state = fixture.state();
        let task = fixture.process_task();
        let reference = publish_task_artifact(&state, &task, &[]).unwrap();
        let root = state.join(&reference.path);
        fs::write(root.join("extra"), b"unexpected").unwrap();
        assert!(verify_task_artifact(&state, task.resource_id(), &reference).is_err());
        fs::remove_file(root.join("extra")).unwrap();
        fs::remove_dir(root.join("files")).unwrap();
        assert!(verify_task_artifact(&state, task.resource_id(), &reference).is_err());
        fs::create_dir(root.join("files")).unwrap();
        let mut manifest: Value =
            serde_json::from_slice(&fs::read(root.join("manifest.json")).unwrap()).unwrap();
        manifest
            .as_object_mut()
            .unwrap()
            .insert("unexpected".into(), Value::Bool(true));
        let bytes = serde_json_canonicalizer::to_vec(&manifest).unwrap();
        fs::write(root.join("manifest.json"), &bytes).unwrap();
        let new_hash = sha256(&bytes);
        let new_reference = reference_for(task.resource_id(), &new_hash).unwrap();
        fs::rename(&root, state.join(&new_reference.path)).unwrap();
        assert!(verify_task_artifact(&state, task.resource_id(), &new_reference).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn linked_entries_are_rejected_before_read_or_gc() {
        use std::os::unix::fs::symlink;
        let fixture = Fixture::new();
        let state = fixture.state();
        let task = fixture.process_task();
        let reference = publish_task_artifact(&state, &task, &[]).unwrap();
        let root = state.join(&reference.path);
        fs::remove_file(root.join("manifest.json")).unwrap();
        symlink(fixture.root.join("outside"), root.join("manifest.json")).unwrap();
        assert!(verify_task_artifact(&state, task.resource_id(), &reference).is_err());
        assert!(
            collect_unreferenced_task_artifact(&state, task.resource_id(), &reference, || Ok(true))
                .is_err()
        );
    }

    #[cfg(unix)]
    #[test]
    fn linked_artifact_parent_is_rejected_without_following_it() {
        use std::os::unix::fs::symlink;
        let fixture = Fixture::new();
        let state = fixture.state();
        let task = fixture.process_task();
        let reference = publish_task_artifact(&state, &task, &[]).unwrap();
        let resources = state.join("resources");
        let elsewhere = fixture.root.join("elsewhere");
        fs::rename(&resources, &elsewhere).unwrap();
        symlink(&elsewhere, &resources).unwrap();
        assert!(verify_task_artifact(&state, task.resource_id(), &reference).is_err());
    }

    #[test]
    fn publication_failure_does_not_replace_existing_bundle() {
        let fixture = Fixture::new();
        let state = fixture.state();
        let task = fixture.process_task();
        let reference = publish_task_artifact(&state, &task, &[]).unwrap();
        let root = state.join(&reference.path);
        fs::write(root.join("extra"), b"keep").unwrap();
        assert!(publish_task_artifact(&state, &task, &[]).is_err());
        assert_eq!(fs::read(root.join("extra")).unwrap(), b"keep");
    }

    #[test]
    fn gc_rechecks_references_and_removes_only_complete_orphans() {
        let fixture = Fixture::new();
        let state = fixture.state();
        let task = fixture.process_task();
        let reference = publish_task_artifact(&state, &task, &[]).unwrap();
        let mut checks = 0;
        assert!(
            !collect_unreferenced_task_artifact(&state, task.resource_id(), &reference, || {
                checks += 1;
                Ok(checks < 2)
            })
            .unwrap()
        );
        assert!(state.join(&reference.path).exists());
        assert!(
            collect_unreferenced_task_artifact(&state, task.resource_id(), &reference, || Ok(true))
                .unwrap()
        );
        assert!(!state.join(&reference.path).exists());
    }

    #[test]
    fn gc_callback_failure_after_quarantine_restores_the_bundle() {
        let fixture = Fixture::new();
        let state = fixture.state();
        let task = fixture.process_task();
        let reference = publish_task_artifact(&state, &task, &[]).unwrap();
        let mut checks = 0;
        assert!(
            collect_unreferenced_task_artifact(&state, task.resource_id(), &reference, || {
                checks += 1;
                if checks == 3 {
                    Err(invalid("injected reference check failure"))
                } else {
                    Ok(true)
                }
            })
            .is_err()
        );
        verify_task_artifact(&state, task.resource_id(), &reference).unwrap();
    }

    #[test]
    fn desired_observe_uses_only_caller_supplied_disposable_directory() {
        let fixture = Fixture::new();
        let disposable = fixture.root.join("disposable");
        fs::create_dir(&disposable).unwrap();
        let state = fixture.state();
        let task = fixture.process_task();
        let verified = build_disposable_observe_artifact(&disposable, &task, &[]).unwrap();
        assert!(verified.root().starts_with(&disposable));
        assert_eq!(fs::read_dir(state).unwrap().count(), 0);
    }
}
