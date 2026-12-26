//! Canonical JCS and SHA-256 hashes for resolved v0.2 file-link definitions.

use std::fmt;
use std::path::PathBuf;

use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::domain::desired::{FileEffect, ResolvedDesired, ResolvedResource};
use crate::domain::directory_copy::{DirectoryCopyDefinition, ResolvedDirectoryCopy};
use crate::domain::directory_link::ResolvedDirectoryLink;
use crate::domain::file_copy::ResolvedFileCopy;
use crate::domain::file_link::ResolvedFileLink;
use crate::domain::ids::FullyQualifiedResourceId;
use crate::domain::paths::ResolvedPath;
use crate::domain::task::{ResolvedTask, TaskApply, TaskExecution, TaskRemoval};

const SHA256_PREFIX: &str = "sha256:";
const RESOLVED_FILE_LINK_FORMAT: &str = "loadout.resolved-file-link.v1";
const RESOLVED_FILE_COPY_FORMAT: &str = "loadout.resolved-file-copy.v1";
const RESOLVED_DIRECTORY_LINK_FORMAT: &str = "loadout.resolved-directory-link.v1";
const RESOLVED_DESIRED_FORMAT: &str = "loadout.resolved-desired.v7";
const RESOLVED_TASK_FORMAT: &str = "loadout.resolved-task.v1";
const TASK_OBSERVE_FORMAT: &str = "loadout.task-observe.v1";

/// A SHA-256 hash of one canonical resolved file-link definition.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct DefinitionHash(String);

impl DefinitionHash {
    /// Parses the persisted `sha256:<lowercase-hex>` representation.
    pub(crate) fn parse(value: impl Into<String>) -> Result<Self, HashParseError> {
        let value = value.into();
        validate_hash(&value)?;
        Ok(Self(value))
    }

    /// Returns the persisted hash representation.
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for DefinitionHash {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// A SHA-256 hash of one normalized task observation.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct ObserveHash(String);

impl ObserveHash {
    pub(crate) fn parse(value: impl Into<String>) -> Result<Self, HashParseError> {
        let value = value.into();
        validate_hash(&value)?;
        Ok(Self(value))
    }
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ObserveHash {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// A SHA-256 hash of the complete canonical Resolved Desired set.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct DesiredHash(String);

impl DesiredHash {
    /// Parses the persisted `sha256:<lowercase-hex>` representation.
    pub(crate) fn parse(value: impl Into<String>) -> Result<Self, HashParseError> {
        let value = value.into();
        validate_hash(&value)?;
        Ok(Self(value))
    }

    /// Returns the persisted hash representation.
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for DesiredHash {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// Produces the definition hash from the exact v0.2 canonical representation.
pub(crate) fn definition_hash(
    resource: &ResolvedFileLink,
) -> Result<DefinitionHash, CanonicalHashError> {
    let definition = canonical_file_definition(
        FileEffect::Link,
        resource.source_path(),
        resource.target_path(),
    )?;
    Ok(DefinitionHash(sha256(&canonical_json(&definition))))
}

/// Produces the definition hash for a resolved file-copy definition.
pub(crate) fn file_copy_definition_hash(
    resource: &ResolvedFileCopy,
) -> Result<DefinitionHash, CanonicalHashError> {
    let definition = canonical_file_definition(
        FileEffect::Copy,
        resource.source_path(),
        resource.target_path(),
    )?;
    Ok(DefinitionHash(sha256(&canonical_json(&definition))))
}

/// Produces the definition hash for a resolved directory-link definition.
pub(crate) fn directory_link_definition_hash(
    resource: &ResolvedDirectoryLink,
) -> Result<DefinitionHash, CanonicalHashError> {
    let definition = canonical_file_definition(
        FileEffect::DirectoryLink,
        resource.source_path(),
        resource.target_path(),
    )?;
    Ok(DefinitionHash(sha256(&canonical_json(&definition))))
}

pub(crate) fn directory_copy_definition_hash(
    definition: &DirectoryCopyDefinition,
) -> Result<DefinitionHash, CanonicalHashError> {
    Ok(DefinitionHash(sha256(&canonical_json(
        &canonical_directory_copy(definition)?,
    ))))
}

fn canonical_directory_copy(
    definition: &DirectoryCopyDefinition,
) -> Result<CanonicalFileDefinition, CanonicalHashError> {
    canonical_file_definition(
        FileEffect::DirectoryCopy,
        &definition.source_path,
        &definition.target_path,
    )
}

pub(crate) fn task_definition_hash(resource: &ResolvedTask) -> DefinitionHash {
    DefinitionHash(sha256(&canonical_json(
        &CanonicalTaskDefinition::from_task(resource),
    )))
}

pub(crate) fn task_observe_hash(resource: &ResolvedTask) -> ObserveHash {
    ObserveHash(sha256(&canonical_json(&CanonicalTaskObserve {
        format: TASK_OBSERVE_FORMAT,
        observe: resource.observe(),
    })))
}

/// Produces the desired-set hash from canonically ordered resolved resources.
pub(crate) fn desired_hash(desired: &ResolvedDesired) -> Result<DesiredHash, CanonicalHashError> {
    desired_hash_with_directory_copies(desired, &[], RESOLVED_DESIRED_FORMAT)
}

pub(crate) fn desired_hash_v8(
    desired: &ResolvedDesired,
    copies: &[ResolvedDirectoryCopy],
) -> Result<DesiredHash, CanonicalHashError> {
    desired_hash_with_directory_copies(desired, copies, "loadout.resolved-desired.v8")
}

fn desired_hash_with_directory_copies(
    desired: &ResolvedDesired,
    copies: &[ResolvedDirectoryCopy],
    format: &'static str,
) -> Result<DesiredHash, CanonicalHashError> {
    let mut resources = desired
        .variants()
        .iter()
        .map(CanonicalDesiredResource::from_resolved)
        .collect::<Result<Vec<_>, _>>()?;
    for copy in copies {
        resources.push(CanonicalDesiredResource {
            definition: CanonicalResolvedDefinition::File(canonical_directory_copy(
                &copy.definition,
            )?),
            resource_id: copy.resource_id.as_str().to_owned(),
        });
    }
    Ok(hash_desired_entries(resources, format))
}

/// Hashes the full update selection's bound file definitions without observing Source content.
pub(crate) fn desired_hash_from_bound_files<'a>(
    tasks: impl IntoIterator<Item = &'a ResolvedTask>,
    files: impl IntoIterator<
        Item = (
            &'a FullyQualifiedResourceId,
            FileEffect,
            &'a ResolvedPath,
            &'a ResolvedPath,
        ),
    >,
) -> Result<DesiredHash, CanonicalHashError> {
    let mut entries = tasks
        .into_iter()
        .map(|task| CanonicalDesiredResource {
            resource_id: task.resource_id().as_str().to_owned(),
            definition: CanonicalResolvedDefinition::Task(CanonicalTaskDefinition::from_task(task)),
        })
        .collect::<Vec<_>>();
    for (id, effect, source, target) in files {
        if effect == FileEffect::DirectoryCopy {
            DirectoryCopyDefinition::validate_paths(source, target)?;
        }
        entries.push(CanonicalDesiredResource {
            resource_id: id.as_str().to_owned(),
            definition: CanonicalResolvedDefinition::File(canonical_file_definition(
                effect, source, target,
            )?),
        });
    }
    Ok(hash_desired_entries(entries, "loadout.resolved-desired.v8"))
}

fn hash_desired_entries(
    mut resources: Vec<CanonicalDesiredResource<'_>>,
    format: &'static str,
) -> DesiredHash {
    resources.sort_by(|left, right| left.resource_id.cmp(&right.resource_id));

    let desired = CanonicalDesired { format, resources };
    DesiredHash(sha256(&canonical_json(&desired)))
}

pub(super) fn canonical_json(value: &impl Serialize) -> Vec<u8> {
    // Every v0.2 hash input below consists only of validated UTF-8 strings and static ASCII literals. Serializing to an in-memory vector cannot fail for that schema, so a failure would indicate an implementation defect.
    serde_json_canonicalizer::to_vec(value)
        .expect("fixed resolved hash schema must serialize as RFC 8785 JCS")
}

pub(super) fn sha256(bytes: &[u8]) -> String {
    format!("{SHA256_PREFIX}{:x}", Sha256::digest(bytes))
}

fn validate_hash(value: &str) -> Result<(), HashParseError> {
    let Some(hex) = value.strip_prefix(SHA256_PREFIX) else {
        return Err(HashParseError::MissingSha256Prefix);
    };
    if hex.len() != 64 {
        return Err(HashParseError::WrongLength);
    }
    if hex
        .bytes()
        .any(|byte| !byte.is_ascii_digit() && !(b'a'..=b'f').contains(&byte))
    {
        return Err(HashParseError::NotLowercaseHex);
    }

    Ok(())
}

#[derive(Serialize)]
struct CanonicalFileDefinition {
    #[serde(rename = "type")]
    resource_type: &'static str,
    target_path: String,
    operation: &'static str,
    kind: &'static str,
    source_path: String,
    format: &'static str,
}

fn canonical_file_definition(
    effect: FileEffect,
    source: &ResolvedPath,
    target: &ResolvedPath,
) -> Result<CanonicalFileDefinition, CanonicalHashError> {
    let (format, kind, operation) = match effect {
        FileEffect::Link => (RESOLVED_FILE_LINK_FORMAT, "file", "link"),
        FileEffect::Copy => (RESOLVED_FILE_COPY_FORMAT, "file", "copy"),
        FileEffect::DirectoryLink => (RESOLVED_DIRECTORY_LINK_FORMAT, "directory", "link"),
        FileEffect::DirectoryCopy => ("loadout.resolved-directory-copy.v1", "directory", "copy"),
    };
    Ok(CanonicalFileDefinition {
        resource_type: "file",
        target_path: resolved_path_utf8(target)?,
        operation,
        kind,
        source_path: resolved_path_utf8(source)?,
        format,
    })
}

#[derive(Serialize)]
struct CanonicalDesired<'a> {
    format: &'static str,
    resources: Vec<CanonicalDesiredResource<'a>>,
}

#[derive(Serialize)]
struct CanonicalDesiredResource<'a> {
    definition: CanonicalResolvedDefinition<'a>,
    resource_id: String,
}

#[derive(Serialize)]
#[serde(untagged)]
enum CanonicalResolvedDefinition<'a> {
    File(CanonicalFileDefinition),
    Task(CanonicalTaskDefinition<'a>),
}

#[derive(Serialize)]
struct CanonicalTaskDefinition<'a> {
    format: &'static str,
    #[serde(rename = "type")]
    resource_type: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    effect_key: Option<&'a str>,
    observe: &'a TaskExecution,
    apply: &'a TaskApply,
    removal: &'a TaskRemoval,
}

impl<'a> CanonicalTaskDefinition<'a> {
    fn from_task(task: &'a ResolvedTask) -> Self {
        Self {
            format: RESOLVED_TASK_FORMAT,
            resource_type: "task",
            effect_key: task.effect_key(),
            observe: task.observe(),
            apply: task.apply(),
            removal: task.removal(),
        }
    }
}

#[derive(Serialize)]
struct CanonicalTaskObserve<'a> {
    format: &'static str,
    observe: &'a TaskExecution,
}

impl<'a> CanonicalDesiredResource<'a> {
    fn from_resolved(resource: &'a ResolvedResource) -> Result<Self, CanonicalHashError> {
        let definition = match resource {
            ResolvedResource::FileLink(resource) => {
                CanonicalResolvedDefinition::File(canonical_file_definition(
                    FileEffect::Link,
                    resource.source_path(),
                    resource.target_path(),
                )?)
            }
            ResolvedResource::FileCopy(resource) => {
                CanonicalResolvedDefinition::File(canonical_file_definition(
                    FileEffect::Copy,
                    resource.source_path(),
                    resource.target_path(),
                )?)
            }
            ResolvedResource::DirectoryLink(resource) => {
                CanonicalResolvedDefinition::File(canonical_file_definition(
                    FileEffect::DirectoryLink,
                    resource.source_path(),
                    resource.target_path(),
                )?)
            }
            ResolvedResource::Task(resource) => {
                CanonicalResolvedDefinition::Task(CanonicalTaskDefinition::from_task(resource))
            }
        };
        Ok(Self {
            definition,
            resource_id: resource.resource_id().as_str().to_owned(),
        })
    }
}

fn resolved_path_utf8(
    path: &crate::domain::paths::ResolvedPath,
) -> Result<String, CanonicalHashError> {
    path.as_path()
        .to_str()
        .map(ToOwned::to_owned)
        .ok_or_else(|| CanonicalHashError::NonUnicodePath {
            path: path.as_path().to_path_buf(),
        })
}

/// The reason a resolved value cannot be rendered as the fixed JCS hash input.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum CanonicalHashError {
    NonUnicodePath { path: PathBuf },
    InvalidNativeComponent { path: PathBuf },
}

impl fmt::Display for CanonicalHashError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NonUnicodePath { path } => write!(
                formatter,
                "resolved path cannot be represented in the UTF-8 canonical hash input: {}",
                path.display()
            ),
            Self::InvalidNativeComponent { path } => write!(
                formatter,
                "resolved path contains a component unsupported by the native filesystem: {:?}",
                path
            ),
        }
    }
}

impl std::error::Error for CanonicalHashError {}

/// The reason a persisted hash string is invalid.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum HashParseError {
    MissingSha256Prefix,
    WrongLength,
    NotLowercaseHex,
}

impl fmt::Display for HashParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingSha256Prefix => {
                formatter.write_str("hash must begin with the sha256: prefix")
            }
            Self::WrongLength => formatter.write_str("sha256 hash must have exactly 64 hex digits"),
            Self::NotLowercaseHex => {
                formatter.write_str("sha256 hash must use lowercase hexadecimal digits")
            }
        }
    }
}

impl std::error::Error for HashParseError {}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use crate::domain::desired::{
        ResolvedDesired, ResolvedOrchestration, ResolvedResourceOrchestration, ResolvedStage,
    };
    use crate::domain::ids::{FullyQualifiedResourceId, ProfileId};
    use crate::domain::paths::ResolvedPath;
    use crate::domain::task::{TaskProcess, TaskRun, TaskStdin};

    #[cfg(unix)]
    fn file_link(resource_id: &str) -> ResolvedFileLink {
        ResolvedFileLink::new(
            FullyQualifiedResourceId::parse(resource_id).unwrap(),
            ResolvedPath::new("/home/example/dotfiles/git/config").unwrap(),
            ResolvedPath::new("/home/example/.gitconfig").unwrap(),
        )
        .unwrap()
    }

    fn process_execution(executable: &str, timeout_seconds: Option<u32>) -> TaskExecution {
        TaskExecution {
            run: TaskRun::Process(TaskProcess {
                executable: executable.into(),
                arguments: vec![],
            }),
            working_directory: "/work".into(),
            inherit_env: vec![],
            stdin: TaskStdin::Closed,
            timeout_seconds,
        }
    }

    #[test]
    fn task_hash_inputs_are_exact_and_observe_approval_is_separate_from_effect_changes() {
        let observe = process_execution("/bin/check", Some(15));
        let apply = TaskApply {
            execution: process_execution("/bin/install", None),
            capture: None,
        };
        let base = ResolvedTask::new(
            FullyQualifiedResourceId::parse("base/job").unwrap(),
            Some("example:key".into()),
            observe.clone(),
            apply.clone(),
            TaskRemoval::Persistent,
        );
        assert_eq!(
            canonical_json(&CanonicalTaskDefinition::from_task(&base)),
            br#"{"apply":{"execution":{"inherit_env":[],"run":{"process":{"arguments":[],"executable":"/bin/install"}},"stdin":"closed","working_directory":"/work"}},"effect_key":"example:key","format":"loadout.resolved-task.v1","observe":{"inherit_env":[],"run":{"process":{"arguments":[],"executable":"/bin/check"}},"stdin":"closed","timeout_seconds":15,"working_directory":"/work"},"removal":{"kind":"persistent"},"type":"task"}"#
        );
        assert_eq!(
            canonical_json(&CanonicalTaskObserve { format: TASK_OBSERVE_FORMAT, observe: &observe }),
            br#"{"format":"loadout.task-observe.v1","observe":{"inherit_env":[],"run":{"process":{"arguments":[],"executable":"/bin/check"}},"stdin":"closed","timeout_seconds":15,"working_directory":"/work"}}"#
        );
        assert_eq!(
            task_definition_hash(&base).as_str(),
            "sha256:bfed2fd33b1a84a6ad672140d0574891329408896df84ccedab5f8b9ffd6debe"
        );
        assert_eq!(
            task_observe_hash(&base).as_str(),
            "sha256:ac91959d695087d5f24dc5c05c49b8b3aca61ee643887a45da367de6699af9fc"
        );
        let desired =
            ResolvedDesired::new(ProfileId::parse("base").unwrap(), [base.clone()]).unwrap();
        assert_eq!(
            desired_hash(&desired).unwrap().as_str(),
            "sha256:85f06c13e98eb4c4dae7a7c6fc400d3f1d8fa16cdfbe6919186be6b6f36ff667"
        );
        let changed_apply = ResolvedTask::new(
            base.resource_id().clone(),
            base.effect_key().map(str::to_owned),
            observe.clone(),
            TaskApply {
                execution: process_execution("/bin/update", None),
                capture: None,
            },
            TaskRemoval::Persistent,
        );
        let changed_remove = ResolvedTask::new(
            base.resource_id().clone(),
            base.effect_key().map(str::to_owned),
            observe.clone(),
            apply.clone(),
            TaskRemoval::Remove {
                execution: Box::new(process_execution("/bin/remove", None)),
            },
        );
        let changed_key = ResolvedTask::new(
            base.resource_id().clone(),
            Some("other:key".into()),
            observe.clone(),
            apply.clone(),
            TaskRemoval::Persistent,
        );
        for changed in [&changed_apply, &changed_remove, &changed_key] {
            assert_ne!(task_definition_hash(&base), task_definition_hash(changed));
            assert_eq!(task_observe_hash(&base), task_observe_hash(changed));
        }
        let mut changed_observe = observe;
        changed_observe.inherit_env.push("PATH".into());
        let changed = ResolvedTask::new(
            base.resource_id().clone(),
            base.effect_key().map(str::to_owned),
            changed_observe,
            apply,
            TaskRemoval::Persistent,
        );
        assert_ne!(task_definition_hash(&base), task_definition_hash(&changed));
        assert_ne!(task_observe_hash(&base), task_observe_hash(&changed));
    }

    #[cfg(unix)]
    #[test]
    fn exact_definition_hash_fixture_uses_the_v0_2_canonical_value() {
        let resource = file_link("base/git-config");

        assert_eq!(
            canonical_json(&canonical_file_definition(FileEffect::Link, resource.source_path(), resource.target_path()).unwrap()),
            br#"{"format":"loadout.resolved-file-link.v1","kind":"file","operation":"link","source_path":"/home/example/dotfiles/git/config","target_path":"/home/example/.gitconfig","type":"file"}"#
        );
        assert_eq!(
            definition_hash(&resource).unwrap().as_str(),
            "sha256:1250e6bf4abdb529664c1444709aeae2ce814e8b97c3984e32d46d9c971b3a5e"
        );
    }

    #[cfg(unix)]
    #[test]
    fn file_copy_definition_hash_uses_its_effect_specific_canonical_value() {
        let resource = ResolvedFileCopy::new(
            FullyQualifiedResourceId::parse("base/copy-config").unwrap(),
            ResolvedPath::new("/home/example/dotfiles/git/config").unwrap(),
            ResolvedPath::new("/home/example/.copyconfig").unwrap(),
            crate::domain::file_copy::ContentFingerprint::parse(format!(
                "sha256:{}",
                "a".repeat(64)
            ))
            .unwrap(),
        )
        .unwrap();

        assert_eq!(
            canonical_json(&canonical_file_definition(FileEffect::Copy, resource.source_path(), resource.target_path()).unwrap()),
            br#"{"format":"loadout.resolved-file-copy.v1","kind":"file","operation":"copy","source_path":"/home/example/dotfiles/git/config","target_path":"/home/example/.copyconfig","type":"file"}"#
        );
        assert_eq!(
            file_copy_definition_hash(&resource).unwrap().as_str(),
            "sha256:519b2af3f86be4b6c4a1ea01ab17bc61a4943f310c950dd12522440c7ebcb1a7"
        );

        let desired = ResolvedDesired::new(
            ProfileId::parse("workstation").unwrap(),
            Vec::<ResolvedResource>::from([file_link("base/git-config").into(), resource.into()]),
        )
        .unwrap();
        assert_eq!(
            desired_hash(&desired).unwrap().as_str(),
            "sha256:557dfb22130a30da4583bff3e15b2987262ff28ac47eac2703b9abebfaff645b"
        );
    }

    #[cfg(unix)]
    #[test]
    fn directory_link_definition_hash_uses_its_effect_specific_canonical_value() {
        let resource = ResolvedDirectoryLink::new(
            FullyQualifiedResourceId::parse("base/nvim").unwrap(),
            ResolvedPath::new("/home/example/dotfiles/nvim").unwrap(),
            ResolvedPath::new("/home/example/.config/nvim").unwrap(),
        )
        .unwrap();

        assert_eq!(
            canonical_json(&canonical_file_definition(FileEffect::DirectoryLink, resource.source_path(), resource.target_path()).unwrap()),
            br#"{"format":"loadout.resolved-directory-link.v1","kind":"directory","operation":"link","source_path":"/home/example/dotfiles/nvim","target_path":"/home/example/.config/nvim","type":"file"}"#
        );
        assert_eq!(
            directory_link_definition_hash(&resource).unwrap().as_str(),
            "sha256:b2a80fead25b86a0a6043d23ede8179d12bc3c775fe73d02541c4d25aad38930"
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_definition_hash_fixture_preserves_case_and_normalized_separators() {
        let resource = ResolvedFileLink::new(
            FullyQualifiedResourceId::parse("base/git-config").unwrap(),
            ResolvedPath::new("C:/Users/Example/Store/git/config").unwrap(),
            ResolvedPath::new(r"C:\Users\Example\.gitconfig").unwrap(),
        )
        .unwrap();
        let differently_cased = ResolvedFileLink::new(
            FullyQualifiedResourceId::parse("base/git-config").unwrap(),
            ResolvedPath::new(r"C:\Users\example\Store\git\config").unwrap(),
            ResolvedPath::new(r"C:\Users\Example\.gitconfig").unwrap(),
        )
        .unwrap();

        assert_eq!(
            canonical_json(&canonical_file_definition(FileEffect::Link, resource.source_path(), resource.target_path()).unwrap()),
            br#"{"format":"loadout.resolved-file-link.v1","kind":"file","operation":"link","source_path":"C:\\Users\\Example\\Store\\git\\config","target_path":"C:\\Users\\Example\\.gitconfig","type":"file"}"#
        );
        assert_eq!(
            definition_hash(&resource).unwrap().as_str(),
            "sha256:97759c73c68d4ada4cd3be914351204cab1cf29a6ce7c91abb4214c0eec4e760"
        );
        assert_ne!(
            definition_hash(&resource).unwrap(),
            definition_hash(&differently_cased).unwrap()
        );
    }

    #[cfg(unix)]
    #[test]
    fn exact_desired_hash_fixture_uses_sorted_resource_identity() {
        let desired = ResolvedDesired::new(
            ProfileId::parse("workstation").unwrap(),
            vec![file_link("base/git-config")],
        )
        .unwrap();

        assert_eq!(
            desired_hash(&desired).unwrap().as_str(),
            "sha256:6a5896b53800def08880cb265f2f890c17462ab1431b1df9bae00c37261fb759"
        );
    }

    #[cfg(unix)]
    #[test]
    fn equal_definitions_with_different_resource_ids_have_equal_definition_and_distinct_desired_hashes()
     {
        let base_resource = file_link("base/git-config");
        let work_resource = file_link("workstation/git-config");
        let base_desired = ResolvedDesired::new(
            ProfileId::parse("base").unwrap(),
            vec![base_resource.clone()],
        )
        .unwrap();
        let work_desired = ResolvedDesired::new(
            ProfileId::parse("workstation").unwrap(),
            vec![work_resource.clone()],
        )
        .unwrap();

        assert_eq!(
            definition_hash(&base_resource).unwrap(),
            definition_hash(&work_resource).unwrap()
        );
        assert_ne!(
            desired_hash(&base_desired).unwrap(),
            desired_hash(&work_desired).unwrap()
        );
    }

    #[cfg(unix)]
    #[test]
    fn desired_hash_is_independent_of_resolved_resource_input_order() {
        let first = file_link("base/git-config");
        let second = ResolvedFileLink::new(
            FullyQualifiedResourceId::parse("base/zsh").unwrap(),
            ResolvedPath::new("/home/example/dotfiles/zsh/.zshrc").unwrap(),
            ResolvedPath::new("/home/example/.zshrc").unwrap(),
        )
        .unwrap();
        let ordered = ResolvedDesired::new(
            ProfileId::parse("workstation").unwrap(),
            vec![first.clone(), second.clone()],
        )
        .unwrap();
        let reversed = ResolvedDesired::new(
            ProfileId::parse("workstation").unwrap(),
            vec![second, first],
        )
        .unwrap();

        assert_eq!(
            desired_hash(&ordered).unwrap(),
            desired_hash(&reversed).unwrap()
        );
    }

    #[cfg(unix)]
    #[test]
    fn desired_hash_excludes_resolved_orchestration_facts() {
        let resource = file_link("base/git-config");
        let plain =
            ResolvedDesired::new(ProfileId::parse("workstation").unwrap(), [resource.clone()])
                .unwrap();
        let ordered = ResolvedDesired::new(ProfileId::parse("workstation").unwrap(), [resource.clone()])
            .unwrap()
            .with_orchestration(ResolvedOrchestration::new(
                vec![ResolvedStage::new("stage/workstation/prepare".to_owned(), Vec::new())],
                vec![ResolvedResourceOrchestration::new(
                    FullyQualifiedResourceId::parse("base/git-config").unwrap(),
                    Some("stage/workstation/prepare".to_owned()),
                    vec![FullyQualifiedResourceId::parse("workstation/prerequisite").unwrap()],
                ).with_provenance(
                    Some("profile=base; include_path=workstation/base; resource=git-config; field=stage".to_owned()),
                    vec![(FullyQualifiedResourceId::parse("workstation/prerequisite").unwrap(), "profile=workstation; include_path=workstation; resource=prerequisite -> base/git-config; field=resource_dependencies".to_owned())],
                )],
            ));
        let edited = ResolvedDesired::new(ProfileId::parse("workstation").unwrap(), [resource.clone()])
            .unwrap()
            .with_orchestration(ResolvedOrchestration::new(
                vec![ResolvedStage::new("stage/workstation/later".to_owned(), Vec::new())],
                vec![ResolvedResourceOrchestration::new(
                    FullyQualifiedResourceId::parse("base/git-config").unwrap(),
                    Some("stage/workstation/later".to_owned()),
                    vec![FullyQualifiedResourceId::parse("workstation/changed").unwrap()],
                ).with_provenance(
                    Some("profile=workstation; include_path=workstation/base; resource=git-config; field=includes.stage".to_owned()),
                    vec![(FullyQualifiedResourceId::parse("workstation/changed").unwrap(), "profile=workstation; include_path=workstation; resource=changed -> base/git-config; field=resource_dependencies".to_owned())],
                )],
            ));

        assert_eq!(
            desired_hash(&plain).unwrap(),
            desired_hash(&ordered).unwrap()
        );
        assert_eq!(
            desired_hash(&ordered).unwrap(),
            desired_hash(&edited).unwrap()
        );
        assert_eq!(
            definition_hash(&resource).unwrap(),
            definition_hash(&file_link("base/git-config")).unwrap()
        );
    }

    #[cfg(unix)]
    #[test]
    fn bound_update_hash_matches_materialized_desired_for_every_file_effect() {
        use crate::domain::directory_copy::{TreeEntry, TreeEntryKind, TreeManifest};
        use crate::domain::file_copy::ContentFingerprint;

        let link = file_link("base/link");
        let copy = ResolvedFileCopy::new(
            FullyQualifiedResourceId::parse("base/copy").unwrap(),
            ResolvedPath::new("/home/example/store/copy").unwrap(),
            ResolvedPath::new("/home/example/copy").unwrap(),
            ContentFingerprint::parse(format!("sha256:{}", "0".repeat(64))).unwrap(),
        )
        .unwrap();
        let directory_link = ResolvedDirectoryLink::new(
            FullyQualifiedResourceId::parse("base/directory-link").unwrap(),
            ResolvedPath::new("/home/example/store/directory-link").unwrap(),
            ResolvedPath::new("/home/example/directory-link").unwrap(),
        )
        .unwrap();
        let tree = ResolvedDirectoryCopy {
            resource_id: FullyQualifiedResourceId::parse("base/tree").unwrap(),
            definition: DirectoryCopyDefinition::new(
                ResolvedPath::new("/home/example/store/tree").unwrap(),
                ResolvedPath::new("/home/example/tree").unwrap(),
            )
            .unwrap(),
            source_tree: TreeManifest::from_observed_entries(vec![TreeEntry {
                path: vec![],
                kind: TreeEntryKind::Directory,
            }])
            .unwrap(),
        };
        let task = ResolvedTask::new(
            FullyQualifiedResourceId::parse("base/task").unwrap(),
            None,
            process_execution("/bin/check", Some(15)),
            TaskApply {
                execution: process_execution("/bin/install", None),
                capture: None,
            },
            TaskRemoval::Persistent,
        );
        let desired = ResolvedDesired::new(
            ProfileId::parse("base").unwrap(),
            [
                ResolvedResource::from(link.clone()),
                copy.clone().into(),
                directory_link.clone().into(),
                task.clone().into(),
            ],
        )
        .unwrap();
        let actual = desired_hash_from_bound_files(
            [&task],
            [
                (
                    &tree.resource_id,
                    FileEffect::DirectoryCopy,
                    &tree.definition.source_path,
                    &tree.definition.target_path,
                ),
                (
                    link.resource_id(),
                    FileEffect::Link,
                    link.source_path(),
                    link.target_path(),
                ),
                (
                    directory_link.resource_id(),
                    FileEffect::DirectoryLink,
                    directory_link.source_path(),
                    directory_link.target_path(),
                ),
                (
                    copy.resource_id(),
                    FileEffect::Copy,
                    copy.source_path(),
                    copy.target_path(),
                ),
            ],
        )
        .unwrap();
        assert_eq!(actual, desired_hash_v8(&desired, &[tree]).unwrap());
    }

    #[test]
    fn persisted_hashes_require_sha256_lowercase_hex_format() {
        let valid = format!("sha256:{}", "a".repeat(64));

        assert_eq!(
            DefinitionHash::parse(valid.clone()).unwrap().as_str(),
            valid
        );
        assert_eq!(DesiredHash::parse(valid).unwrap().as_str().len(), 71);
        assert_eq!(
            DefinitionHash::parse("sha512:abcd").unwrap_err(),
            HashParseError::MissingSha256Prefix
        );
        assert_eq!(
            DefinitionHash::parse(format!("sha256:{}", "a".repeat(63))).unwrap_err(),
            HashParseError::WrongLength
        );
        assert_eq!(
            DefinitionHash::parse(format!("sha256:{}", "A".repeat(64))).unwrap_err(),
            HashParseError::NotLowercaseHex
        );
    }
}
