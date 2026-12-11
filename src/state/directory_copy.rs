//! Closed schema-8 Directory Copy records and their in-memory transitions.

use std::fmt;
use std::path::Component;

use serde::{Deserialize, Deserializer, Serialize};

use crate::domain::directory_copy::{
    DirectoryCopyAction, DirectoryCopyDefinition, DirectoryCopyTemporary, KnownDirectoryCopy,
    TreeEntry, TreeEntryKind, TreeFingerprint, TreeManifest,
};
use crate::domain::file_copy::ContentFingerprint;
use crate::domain::hashes::{DefinitionHash, directory_copy_definition_hash};
use crate::domain::ids::FullyQualifiedResourceId;
use crate::domain::paths::{ResolvedPath, is_native_tree_component};
use crate::domain::plan::ActionKind;
use crate::state::codec::{decode_path, encode_path};
use crate::state::operation::ActionStatus;
use crate::strict_json::{self, Object};

#[derive(Debug)]
pub(crate) struct DirectoryCopyRecordError(String);

impl fmt::Display for DirectoryCopyRecordError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "invalid Directory Copy record: {}", self.0)
    }
}

impl std::error::Error for DirectoryCopyRecordError {}

fn invalid(message: impl Into<String>) -> DirectoryCopyRecordError {
    DirectoryCopyRecordError(message.into())
}

fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(deserializer).map(Some)
}

fn encode_tree_path(path: &ResolvedPath) -> Result<String, DirectoryCopyRecordError> {
    encode_path(path).map_err(|error| invalid(error.to_string()))
}

fn decode_tree_path(value: &str) -> Result<ResolvedPath, DirectoryCopyRecordError> {
    let path = decode_path(value.to_owned()).map_err(|error| invalid(error.to_string()))?;
    let exact = path.as_path().to_str() == Some(value);
    let components_valid = path
        .as_path()
        .components()
        .all(|component| match component {
            Component::Normal(name) => name.to_str().is_some_and(is_native_tree_component),
            _ => true,
        });
    if !exact || !components_valid {
        return Err(invalid(format!("invalid normalized path {value:?}")));
    }
    Ok(path)
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(transparent)]
pub(super) struct PersistedDirectoryCopyKnown(Object<KnownFields>);

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct KnownFields {
    definition_hash: String,
    #[serde(deserialize_with = "strict_json::object")]
    effect: TreeEffect,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum TreeEffect {
    DirectoryCopy {
        source_path: String,
        target_path: String,
        content_fingerprint: String,
        #[serde(deserialize_with = "strict_json::objects")]
        entries: Vec<TreeEntryRecord>,
    },
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum TreeEntryRecord {
    Directory {
        path: Vec<String>,
    },
    File {
        path: Vec<String>,
        content_fingerprint: String,
    },
}

impl From<&TreeEntry> for TreeEntryRecord {
    fn from(entry: &TreeEntry) -> Self {
        match &entry.kind {
            TreeEntryKind::Directory => Self::Directory {
                path: entry.path.clone(),
            },
            TreeEntryKind::File(fingerprint) => Self::File {
                path: entry.path.clone(),
                content_fingerprint: fingerprint.as_str().to_owned(),
            },
        }
    }
}

impl TryFrom<&TreeEntryRecord> for TreeEntry {
    type Error = DirectoryCopyRecordError;

    fn try_from(entry: &TreeEntryRecord) -> Result<Self, Self::Error> {
        let (path, kind) = match entry {
            TreeEntryRecord::Directory { path } => (path, TreeEntryKind::Directory),
            TreeEntryRecord::File {
                path,
                content_fingerprint,
            } => (
                path,
                TreeEntryKind::File(
                    ContentFingerprint::parse(content_fingerprint)
                        .map_err(|error| invalid(error.to_string()))?,
                ),
            ),
        };
        Ok(Self {
            path: path.clone(),
            kind,
        })
    }
}

impl PersistedDirectoryCopyKnown {
    pub(super) fn from_known(known: &KnownDirectoryCopy) -> Result<Self, DirectoryCopyRecordError> {
        let record = Self(Object(KnownFields {
            definition_hash: known.definition_hash.as_str().to_owned(),
            effect: TreeEffect::from_known(known)?,
        }));
        let Self(Object(fields)) = &record;
        fields
            .effect
            .decode_known(&known.resource_id, &fields.definition_hash)?;
        Ok(record)
    }

    pub(super) fn into_known(
        self,
        resource_id: &FullyQualifiedResourceId,
    ) -> Result<KnownDirectoryCopy, DirectoryCopyRecordError> {
        let Self(Object(fields)) = self;
        fields
            .effect
            .decode_known(resource_id, &fields.definition_hash)
    }
}

impl TreeEffect {
    fn from_known(known: &KnownDirectoryCopy) -> Result<Self, DirectoryCopyRecordError> {
        Ok(Self::DirectoryCopy {
            source_path: encode_tree_path(&known.definition.source_path)?,
            target_path: encode_tree_path(&known.definition.target_path)?,
            content_fingerprint: known.applied_tree.fingerprint().as_str().to_owned(),
            entries: known
                .applied_tree
                .entries()
                .iter()
                .map(Into::into)
                .collect(),
        })
    }

    fn decode_known(
        &self,
        resource_id: &FullyQualifiedResourceId,
        definition_hash: &str,
    ) -> Result<KnownDirectoryCopy, DirectoryCopyRecordError> {
        let Self::DirectoryCopy {
            source_path,
            target_path,
            content_fingerprint,
            entries,
        } = self;
        let definition = DirectoryCopyDefinition::new(
            decode_tree_path(source_path)?,
            decode_tree_path(target_path)?,
        )
        .map_err(|error| invalid(error.to_string()))?;
        let definition_hash =
            DefinitionHash::parse(definition_hash).map_err(|error| invalid(error.to_string()))?;
        if directory_copy_definition_hash(&definition)
            .map_err(|error| invalid(error.to_string()))?
            != definition_hash
        {
            return Err(invalid(
                "definition hash does not match Source and Target paths",
            ));
        }
        let fingerprint = TreeFingerprint::parse(content_fingerprint)
            .map_err(|error| invalid(error.to_string()))?;
        let applied_tree = TreeManifest::from_recorded_entries(
            entries
                .iter()
                .map(TryInto::try_into)
                .collect::<Result<_, _>>()?,
            &fingerprint,
        )
        .map_err(|error| invalid(error.to_string()))?;
        Ok(KnownDirectoryCopy {
            resource_id: resource_id.clone(),
            definition_hash,
            definition,
            applied_tree,
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(transparent)]
pub(crate) struct PersistedDirectoryCopyAction(Object<ActionFields>);

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ActionFields {
    kind: TreeActionKind,
    resource_id: String,
    status: TreeActionStatus,
    #[serde(deserialize_with = "strict_json::object")]
    precondition: Predicate,
    postcondition: Postcondition,
    #[serde(
        default,
        deserialize_with = "strict_json::present_object",
        skip_serializing_if = "Option::is_none"
    )]
    old_effect: Option<TreeEffect>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    old_definition_hash: Option<String>,
    #[serde(
        default,
        deserialize_with = "strict_json::present_object",
        skip_serializing_if = "Option::is_none"
    )]
    final_effect: Option<TreeEffect>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    definition_hash: Option<String>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    temporary: Option<Object<Temporary>>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    temporary_staged: Option<bool>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    removal_started: Option<bool>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    publication_attempted: Option<bool>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    publication_verified: Option<bool>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    temporary_cleanup_guard: Option<TemporaryCleanupGuard>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum TreeActionKind {
    CreateDirectoryCopy,
    ReplaceDirectoryCopy,
    RemoveDirectoryCopy,
    ForgetMissing,
}

impl From<TreeActionKind> for ActionKind {
    fn from(kind: TreeActionKind) -> Self {
        match kind {
            TreeActionKind::CreateDirectoryCopy => Self::CreateDirectoryCopy,
            TreeActionKind::ReplaceDirectoryCopy => Self::ReplaceDirectoryCopy,
            TreeActionKind::RemoveDirectoryCopy => Self::RemoveDirectoryCopy,
            TreeActionKind::ForgetMissing => Self::ForgetMissing,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum TreeActionStatus {
    Pending,
    Running,
    Succeeded,
    Failed,
    Skipped,
    Uncertain,
}

impl From<TreeActionStatus> for ActionStatus {
    fn from(status: TreeActionStatus) -> Self {
        match status {
            TreeActionStatus::Pending => Self::Pending,
            TreeActionStatus::Running => Self::Running,
            TreeActionStatus::Succeeded => Self::Succeeded,
            TreeActionStatus::Failed => Self::Failed,
            TreeActionStatus::Skipped => Self::Skipped,
            TreeActionStatus::Uncertain => Self::Uncertain,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Predicate {
    Missing {
        target_path: String,
    },
    ExpectedDirectoryCopy {
        target_path: String,
        content_fingerprint: String,
    },
}

impl Predicate {
    fn missing(target_path: &str) -> Self {
        Self::Missing {
            target_path: target_path.to_owned(),
        }
    }

    fn expected(target_path: &str, fingerprint: &TreeFingerprint) -> Self {
        Self::ExpectedDirectoryCopy {
            target_path: target_path.to_owned(),
            content_fingerprint: fingerprint.as_str().to_owned(),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(untagged)]
enum Postcondition {
    Single(#[serde(deserialize_with = "strict_json::object")] Predicate),
    Published(Object<Publication>),
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Publication {
    #[serde(deserialize_with = "strict_json::object")]
    target: Predicate,
    #[serde(deserialize_with = "strict_json::object")]
    temporary: Predicate,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Temporary {
    path: String,
    #[serde(deserialize_with = "strict_json::object")]
    predicate: Predicate,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TemporaryCleanupGuard {
    Clear,
    Checking,
    Blocked,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct DirectoryCopyProgress {
    pub(crate) temporary_staged: bool,
    pub(crate) removal_started: bool,
    pub(crate) publication_attempted: bool,
    pub(crate) publication_verified: bool,
    pub(crate) temporary_cleanup_guard: Option<TemporaryCleanupGuard>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct RecordedDirectoryCopyAction {
    action: DirectoryCopyAction,
    temporary: Option<DirectoryCopyTemporary>,
    status: ActionStatus,
    progress: DirectoryCopyProgress,
}

impl RecordedDirectoryCopyAction {
    pub(crate) fn action(&self) -> &DirectoryCopyAction {
        &self.action
    }

    pub(crate) fn temporary(&self) -> Option<&DirectoryCopyTemporary> {
        self.temporary.as_ref()
    }

    pub(crate) fn old(&self) -> Option<&KnownDirectoryCopy> {
        match &self.action {
            DirectoryCopyAction::Create { old, .. } => old.as_ref(),
            DirectoryCopyAction::Replace { old, .. }
            | DirectoryCopyAction::Remove(old)
            | DirectoryCopyAction::ForgetMissing(old) => Some(old),
        }
    }

    pub(crate) fn final_effect(&self) -> Option<&KnownDirectoryCopy> {
        match &self.action {
            DirectoryCopyAction::Create { final_effect, .. }
            | DirectoryCopyAction::Replace { final_effect, .. } => Some(final_effect),
            DirectoryCopyAction::Remove(_) | DirectoryCopyAction::ForgetMissing(_) => None,
        }
    }

    fn effect(&self) -> &KnownDirectoryCopy {
        self.final_effect()
            .or_else(|| self.old())
            .expect("Directory Copy action has an old or final effect")
    }

    pub(crate) fn resource_id(&self) -> &FullyQualifiedResourceId {
        &self.effect().resource_id
    }

    pub(crate) fn target_path(&self) -> &ResolvedPath {
        &self.effect().definition.target_path
    }

    pub(crate) fn kind(&self) -> ActionKind {
        match self.action {
            DirectoryCopyAction::Create { .. } => ActionKind::CreateDirectoryCopy,
            DirectoryCopyAction::Replace { .. } => ActionKind::ReplaceDirectoryCopy,
            DirectoryCopyAction::Remove(_) => ActionKind::RemoveDirectoryCopy,
            DirectoryCopyAction::ForgetMissing(_) => ActionKind::ForgetMissing,
        }
    }

    pub(crate) fn status(&self) -> ActionStatus {
        self.status
    }

    pub(crate) fn progress(&self) -> DirectoryCopyProgress {
        self.progress
    }
}

/// Progress events are recorded only after their required execution evidence exists.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DirectoryCopyTransition {
    Running,
    Staged,
    RemovalStarted,
    PublicationAttempted,
    PublicationVerified,
    ArmGuard,
    ClearGuard,
    BlockGuard,
    Skipped,
    AbandonUnstarted,
    Succeeded,
    Failed,
    Uncertain,
    RecoveredSucceeded,
    RecoveredFailed,
}

impl PersistedDirectoryCopyAction {
    pub(crate) fn new(
        action: &DirectoryCopyAction,
        temporary: Option<&DirectoryCopyTemporary>,
    ) -> Result<Self, DirectoryCopyRecordError> {
        let (kind, old, final_effect) = match action {
            DirectoryCopyAction::Create { old, final_effect } => (
                TreeActionKind::CreateDirectoryCopy,
                old.as_ref(),
                Some(final_effect),
            ),
            DirectoryCopyAction::Replace { old, final_effect } => (
                TreeActionKind::ReplaceDirectoryCopy,
                Some(old),
                Some(final_effect),
            ),
            DirectoryCopyAction::Remove(old) => {
                (TreeActionKind::RemoveDirectoryCopy, Some(old), None)
            }
            DirectoryCopyAction::ForgetMissing(old) => {
                (TreeActionKind::ForgetMissing, Some(old), None)
            }
        };
        let effect = final_effect
            .or(old)
            .expect("Directory Copy action has an effect");
        if old.is_some_and(|old| old.resource_id != effect.resource_id) {
            return Err(invalid("old and final resource IDs differ"));
        }
        let target_path = encode_tree_path(&effect.definition.target_path)?;
        let precondition = match kind {
            TreeActionKind::CreateDirectoryCopy | TreeActionKind::ForgetMissing => {
                Predicate::missing(&target_path)
            }
            TreeActionKind::ReplaceDirectoryCopy | TreeActionKind::RemoveDirectoryCopy => {
                let old = old.expect("replace and remove have an old effect");
                Predicate::expected(&target_path, old.applied_tree.fingerprint())
            }
        };
        let temporary = temporary
            .map(|temporary| {
                let path = encode_tree_path(&temporary.path)?;
                let predicate = Predicate::expected(&path, &temporary.fingerprint);
                Ok(Object(Temporary { path, predicate }))
            })
            .transpose()?;
        let postcondition = match (final_effect, &temporary) {
            (Some(final_effect), Some(Object(temporary))) => {
                Postcondition::Published(Object(Publication {
                    target: Predicate::expected(
                        &target_path,
                        final_effect.applied_tree.fingerprint(),
                    ),
                    temporary: Predicate::missing(&temporary.path),
                }))
            }
            (None, None) => Postcondition::Single(Predicate::missing(&target_path)),
            _ => return Err(invalid("temporary presence does not match action kind")),
        };
        let record = Self(Object(ActionFields {
            kind,
            resource_id: effect.resource_id.as_str().to_owned(),
            status: TreeActionStatus::Pending,
            precondition,
            postcondition,
            old_effect: old.map(TreeEffect::from_known).transpose()?,
            old_definition_hash: old.map(|old| old.definition_hash.as_str().to_owned()),
            final_effect: final_effect.map(TreeEffect::from_known).transpose()?,
            definition_hash: final_effect.map(|effect| effect.definition_hash.as_str().to_owned()),
            temporary,
            temporary_staged: final_effect.map(|_| false),
            removal_started: matches!(
                kind,
                TreeActionKind::ReplaceDirectoryCopy | TreeActionKind::RemoveDirectoryCopy
            )
            .then_some(false),
            publication_attempted: final_effect.map(|_| false),
            publication_verified: final_effect.map(|_| false),
            temporary_cleanup_guard: final_effect.map(|_| TemporaryCleanupGuard::Clear),
        }));
        record.decode()?;
        Ok(record)
    }

    pub(super) fn status(&self) -> ActionStatus {
        self.0.0.status.into()
    }

    pub(super) fn resource_id(&self) -> &str {
        &self.0.0.resource_id
    }

    pub(super) fn kind(&self) -> ActionKind {
        self.0.0.kind.into()
    }

    pub(crate) fn decode(&self) -> Result<RecordedDirectoryCopyAction, DirectoryCopyRecordError> {
        let Object(fields) = &self.0;
        let resource_id = FullyQualifiedResourceId::parse(&fields.resource_id)
            .map_err(|error| invalid(error.to_string()))?;
        let old = decode_effect(
            &resource_id,
            fields.old_effect.as_ref(),
            fields.old_definition_hash.as_deref(),
        )?;
        let final_effect = decode_effect(
            &resource_id,
            fields.final_effect.as_ref(),
            fields.definition_hash.as_deref(),
        )?;
        if let (Some(old), Some(final_effect)) = (&old, &final_effect)
            && old.definition.target_path != final_effect.definition.target_path
        {
            return Err(invalid("old and final Target paths differ"));
        }

        let action = match (fields.kind, old, final_effect) {
            (TreeActionKind::CreateDirectoryCopy, old, Some(final_effect)) => {
                DirectoryCopyAction::Create { old, final_effect }
            }
            (TreeActionKind::ReplaceDirectoryCopy, Some(old), Some(final_effect)) => {
                if old.definition_hash == final_effect.definition_hash
                    && old.applied_tree.fingerprint() == final_effect.applied_tree.fingerprint()
                {
                    return Err(invalid("replacement requires a changed definition or tree"));
                }
                DirectoryCopyAction::Replace { old, final_effect }
            }
            (TreeActionKind::RemoveDirectoryCopy, Some(old), None) => {
                DirectoryCopyAction::Remove(old)
            }
            (TreeActionKind::ForgetMissing, Some(old), None) => {
                DirectoryCopyAction::ForgetMissing(old)
            }
            _ => {
                return Err(invalid(
                    "old and final effect presence does not match action kind",
                ));
            }
        };
        let mut record = RecordedDirectoryCopyAction {
            action,
            temporary: None,
            status: fields.status.into(),
            progress: fields.progress_fields().validate(fields.kind)?,
        };
        record.temporary = fields.validate_conditions(&record)?;
        Ok(record)
    }

    pub(super) fn transition(
        &mut self,
        transition: DirectoryCopyTransition,
    ) -> Result<(), DirectoryCopyRecordError> {
        let Object(fields) = &mut self.0;
        let mut next = fields.progress_fields();
        next.validate(fields.kind)?;
        next.transition(transition)?;
        next.validate(fields.kind)?;
        fields.install_progress(next);
        Ok(())
    }
}

fn decode_effect(
    resource_id: &FullyQualifiedResourceId,
    effect: Option<&TreeEffect>,
    hash: Option<&str>,
) -> Result<Option<KnownDirectoryCopy>, DirectoryCopyRecordError> {
    match (effect, hash) {
        (None, None) => Ok(None),
        (Some(effect), Some(hash)) => effect.decode_known(resource_id, hash).map(Some),
        _ => Err(invalid("effect and definition hash must occur together")),
    }
}

impl ActionFields {
    fn validate_conditions(
        &self,
        record: &RecordedDirectoryCopyAction,
    ) -> Result<Option<DirectoryCopyTemporary>, DirectoryCopyRecordError> {
        let target = record.target_path();
        let target_path = encode_tree_path(target)?;
        let precondition = match &record.action {
            DirectoryCopyAction::Create { .. } | DirectoryCopyAction::ForgetMissing(_) => {
                Predicate::missing(&target_path)
            }
            DirectoryCopyAction::Replace { old, .. } | DirectoryCopyAction::Remove(old) => {
                Predicate::expected(&target_path, old.applied_tree.fingerprint())
            }
        };
        if self.precondition != precondition {
            return Err(invalid("precondition does not match the recorded action"));
        }
        match (record.final_effect(), &self.temporary, &self.postcondition) {
            (None, None, Postcondition::Single(predicate))
                if *predicate == Predicate::missing(&target_path) =>
            {
                Ok(None)
            }
            (
                Some(final_effect),
                Some(Object(temporary)),
                Postcondition::Published(Object(post)),
            ) => {
                let path = decode_tree_path(&temporary.path)?;
                if path == *target
                    || path.as_path().file_name().is_none()
                    || path.as_path().parent() != target.as_path().parent()
                {
                    return Err(invalid(
                        "temporary must be a distinct sibling of the Target",
                    ));
                }
                let fingerprint = final_effect.applied_tree.fingerprint();
                if temporary.predicate != Predicate::expected(&temporary.path, fingerprint)
                    || post.target != Predicate::expected(&target_path, fingerprint)
                    || post.temporary != Predicate::missing(&temporary.path)
                {
                    return Err(invalid(
                        "temporary or final predicate does not match the final effect",
                    ));
                }
                Ok(Some(DirectoryCopyTemporary {
                    path,
                    fingerprint: fingerprint.clone(),
                }))
            }
            _ => Err(invalid("postcondition does not match the recorded action")),
        }
    }

    fn progress_fields(&self) -> ProgressFields {
        ProgressFields {
            status: self.status,
            temporary_staged: self.temporary_staged,
            removal_started: self.removal_started,
            publication_attempted: self.publication_attempted,
            publication_verified: self.publication_verified,
            temporary_cleanup_guard: self.temporary_cleanup_guard,
        }
    }

    fn install_progress(&mut self, progress: ProgressFields) {
        self.status = progress.status;
        self.temporary_staged = progress.temporary_staged;
        self.removal_started = progress.removal_started;
        self.publication_attempted = progress.publication_attempted;
        self.publication_verified = progress.publication_verified;
        self.temporary_cleanup_guard = progress.temporary_cleanup_guard;
    }
}

struct ProgressFields {
    status: TreeActionStatus,
    temporary_staged: Option<bool>,
    removal_started: Option<bool>,
    publication_attempted: Option<bool>,
    publication_verified: Option<bool>,
    temporary_cleanup_guard: Option<TemporaryCleanupGuard>,
}

impl ProgressFields {
    fn validate(
        &self,
        kind: TreeActionKind,
    ) -> Result<DirectoryCopyProgress, DirectoryCopyRecordError> {
        use TemporaryCleanupGuard::{Blocked, Checking, Clear};
        use TreeActionKind::{CreateDirectoryCopy, RemoveDirectoryCopy, ReplaceDirectoryCopy};
        use TreeActionStatus::{Failed, Pending, Running, Skipped, Succeeded};

        let publishing = matches!(kind, CreateDirectoryCopy | ReplaceDirectoryCopy);
        let removing = matches!(kind, ReplaceDirectoryCopy | RemoveDirectoryCopy);
        if self.temporary_staged.is_some() != publishing
            || self.publication_attempted.is_some() != publishing
            || self.publication_verified.is_some() != publishing
            || self.temporary_cleanup_guard.is_some() != publishing
            || self.removal_started.is_some() != removing
        {
            return Err(invalid(
                "progress field presence does not match action kind",
            ));
        }
        let progress = DirectoryCopyProgress {
            temporary_staged: self.temporary_staged.unwrap_or(false),
            removal_started: self.removal_started.unwrap_or(false),
            publication_attempted: self.publication_attempted.unwrap_or(false),
            publication_verified: self.publication_verified.unwrap_or(false),
            temporary_cleanup_guard: self.temporary_cleanup_guard,
        };
        let guard_armed = matches!(progress.temporary_cleanup_guard, Some(Checking | Blocked));
        let guard_blocked = progress.temporary_cleanup_guard == Some(Blocked);
        if (guard_armed
            || progress.publication_attempted
            || (publishing && progress.removal_started))
            && !progress.temporary_staged
        {
            return Err(invalid("staging prerequisite is missing"));
        }
        if (progress.publication_verified && !progress.publication_attempted)
            || (progress.publication_attempted && removing && !progress.removal_started)
        {
            return Err(invalid("publication prerequisite is missing"));
        }
        match self.status {
            Pending | Skipped
                if progress.temporary_staged
                    || progress.removal_started
                    || progress
                        .temporary_cleanup_guard
                        .is_some_and(|guard| guard != Clear) =>
            {
                return Err(invalid("unstarted action has execution progress"));
            }
            Running if guard_blocked => return Err(invalid("running action has blocked guard")),
            Succeeded
                if (publishing && !progress.publication_verified)
                    || (removing && !progress.removal_started) =>
            {
                return Err(invalid("succeeded action lacks the required progress"));
            }
            Failed if progress.publication_verified => {
                return Err(invalid("failed action has verified publication"));
            }
            _ => {}
        }
        if guard_blocked && progress.publication_verified {
            return Err(invalid("blocked guard conflicts with verified publication"));
        }
        Ok(progress)
    }

    fn transition(
        &mut self,
        transition: DirectoryCopyTransition,
    ) -> Result<(), DirectoryCopyRecordError> {
        use DirectoryCopyTransition as Transition;
        use TemporaryCleanupGuard::{Blocked, Checking, Clear};
        use TreeActionStatus as Status;

        let running = self.status == Status::Running;
        let unresolved = running || self.status == Status::Uncertain;
        let clear = self
            .temporary_cleanup_guard
            .is_none_or(|guard| guard == Clear);
        let checking = self.temporary_cleanup_guard == Some(Checking);
        match transition {
            Transition::Running if self.status == Status::Pending => self.status = Status::Running,
            Transition::Skipped if self.status == Status::Pending => self.status = Status::Skipped,
            Transition::AbandonUnstarted if self.status == Status::Pending => {
                self.status = Status::Failed;
            }
            Transition::Staged if running && self.temporary_staged == Some(false) => {
                self.temporary_staged = Some(true);
            }
            Transition::RemovalStarted
                if running && clear && self.removal_started == Some(false) =>
            {
                self.removal_started = Some(true);
            }
            Transition::PublicationAttempted
                if running && clear && self.publication_attempted == Some(false) =>
            {
                self.publication_attempted = Some(true);
            }
            Transition::PublicationVerified
                if running && checking && self.publication_verified == Some(false) =>
            {
                self.publication_verified = Some(true);
            }
            Transition::ArmGuard
                if running
                    && self.temporary_cleanup_guard == Some(Clear)
                    && self.publication_verified == Some(false) =>
            {
                self.temporary_cleanup_guard = Some(Checking);
            }
            Transition::ClearGuard if running && checking => {
                self.temporary_cleanup_guard = Some(Clear);
            }
            Transition::BlockGuard if running && checking => {
                self.temporary_cleanup_guard = Some(Blocked);
                self.status = Status::Uncertain;
            }
            Transition::Succeeded if running => self.status = Status::Succeeded,
            Transition::Failed if running && clear => self.status = Status::Failed,
            Transition::Uncertain if unresolved => self.status = Status::Uncertain,
            Transition::RecoveredSucceeded if unresolved => self.status = Status::Succeeded,
            Transition::RecoveredFailed if unresolved => self.status = Status::Failed,
            _ => {
                return Err(invalid(format!(
                    "cannot record {transition:?} from {:?}",
                    self.status
                )));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use sha2::{Digest, Sha256};

    fn path(name: &str) -> ResolvedPath {
        let root = if cfg!(windows) {
            r"C:\fixture"
        } else {
            "/fixture"
        };
        ResolvedPath::new(std::path::Path::new(root).join(name)).unwrap()
    }

    fn file_hash(fill: char) -> ContentFingerprint {
        ContentFingerprint::parse(format!("sha256:{}", fill.to_string().repeat(64))).unwrap()
    }

    fn tree(source: &str, fill: char) -> KnownDirectoryCopy {
        let definition = DirectoryCopyDefinition::new(path(source), path("target")).unwrap();
        let definition_hash = directory_copy_definition_hash(&definition).unwrap();
        let applied_tree = TreeManifest::from_observed_entries(vec![
            TreeEntry {
                path: vec![],
                kind: TreeEntryKind::Directory,
            },
            TreeEntry {
                path: vec!["subdir".into()],
                kind: TreeEntryKind::Directory,
            },
            TreeEntry {
                path: vec!["subdir".into(), "file".into()],
                kind: TreeEntryKind::File(file_hash(fill)),
            },
        ])
        .unwrap();
        KnownDirectoryCopy {
            resource_id: FullyQualifiedResourceId::parse("profile/tree").unwrap(),
            definition_hash,
            definition,
            applied_tree,
        }
    }

    fn temporary(effect: &KnownDirectoryCopy) -> DirectoryCopyTemporary {
        DirectoryCopyTemporary {
            path: path("temporary"),
            fingerprint: effect.applied_tree.fingerprint().clone(),
        }
    }

    fn replacement() -> PersistedDirectoryCopyAction {
        let effect = tree("new_source", '2');
        let temporary = temporary(&effect);
        PersistedDirectoryCopyAction::new(
            &DirectoryCopyAction::Replace {
                old: tree("old_source", '1'),
                final_effect: effect,
            },
            Some(&temporary),
        )
        .unwrap()
    }

    fn decode_known(
        wire: Value,
        resource_id: &FullyQualifiedResourceId,
    ) -> Result<KnownDirectoryCopy, DirectoryCopyRecordError> {
        serde_json::from_value::<PersistedDirectoryCopyKnown>(wire)
            .map_err(|error| invalid(error.to_string()))?
            .into_known(resource_id)
    }

    fn decode_action(wire: Value) -> Result<RecordedDirectoryCopyAction, DirectoryCopyRecordError> {
        serde_json::from_value::<PersistedDirectoryCopyAction>(wire)
            .map_err(|error| invalid(error.to_string()))?
            .decode()
    }

    #[test]
    fn directory_copy_records_reject_positional_objects() {
        let wire = serde_json::to_value(replacement()).unwrap();
        let mut changed = wire.clone();
        changed["old_effect"]["entries"][0] = json!(["directory", []]);
        assert!(decode_action(changed).is_err());
        let mut changed = wire;
        let path = changed["postcondition"]["temporary"]["target_path"].clone();
        changed["postcondition"]["temporary"] = json!(["missing", path]);
        assert!(decode_action(changed).is_err());
    }

    #[test]
    fn identical_tree_fingerprints_require_a_definition_change_for_replacement() {
        let old = tree("old_source", '1');
        let temp = temporary(&old);
        let replace = |final_effect| {
            PersistedDirectoryCopyAction::new(
                &DirectoryCopyAction::Replace {
                    old: old.clone(),
                    final_effect,
                },
                Some(&temp),
            )
        };
        assert!(replace(old.clone()).is_err());
        assert!(replace(tree("new_source", '1')).is_ok());
    }

    #[test]
    fn directory_copy_records_round_trip_each_exact_action() {
        let old = tree("old_source", '1');
        let final_effect = tree("new_source", '2');
        let temporary = temporary(&final_effect);
        let records = [
            (
                DirectoryCopyAction::Create {
                    old: None,
                    final_effect: final_effect.clone(),
                },
                "create_directory_copy",
                Some(&temporary),
            ),
            (
                DirectoryCopyAction::Create {
                    old: Some(old.clone()),
                    final_effect: final_effect.clone(),
                },
                "create_directory_copy",
                Some(&temporary),
            ),
            (
                DirectoryCopyAction::Replace {
                    old: old.clone(),
                    final_effect,
                },
                "replace_directory_copy",
                Some(&temporary),
            ),
            (
                DirectoryCopyAction::Remove(old.clone()),
                "remove_directory_copy",
                None,
            ),
            (
                DirectoryCopyAction::ForgetMissing(old),
                "forget_missing",
                None,
            ),
        ];
        for (action, name, temporary) in records {
            let record = PersistedDirectoryCopyAction::new(&action, temporary).unwrap();
            let wire = serde_json::to_value(record).unwrap();
            assert_eq!(wire["kind"], name);
            let decoded = decode_action(wire).unwrap();
            assert_eq!(decoded.action(), &action);
            assert_eq!(decoded.temporary(), temporary);
            assert_eq!(decoded.status(), ActionStatus::Pending);
        }
    }

    #[test]
    fn directory_copy_known_requires_normalized_paths_and_exact_manifest() {
        let known = tree("source", '1');
        let persisted = PersistedDirectoryCopyKnown::from_known(&known).unwrap();
        let wire = serde_json::to_value(persisted).unwrap();
        assert_eq!(
            decode_known(wire.clone(), &known.resource_id).unwrap(),
            known
        );

        for (field, value) in [
            ("/definition_hash", json!(file_hash('9').as_str())),
            ("/effect/source_path", json!("relative/source")),
            (
                "/effect/target_path",
                json!(format!(
                    "{}/.",
                    wire["effect"]["target_path"].as_str().unwrap()
                )),
            ),
            (
                "/effect/content_fingerprint",
                json!(file_hash('9').as_str()),
            ),
            ("/effect/entries/1/kind", json!("symlink")),
            ("/effect/entries/2/content_fingerprint", json!("sha256:no")),
        ] {
            let mut malformed = wire.clone();
            *malformed.pointer_mut(field).unwrap() = value;
            assert!(
                decode_known(malformed, &known.resource_id).is_err(),
                "{field}"
            );
        }

        let root = &wire["effect"]["entries"][0];
        let directory = &wire["effect"]["entries"][1];
        let file = &wire["effect"]["entries"][2];
        let invalid_manifests = [
            json!([]),
            json!([directory, file]),
            json!([root, directory, directory, file]),
            json!([root, file, directory]),
            json!([root, file]),
            json!([root, {"kind":"file","path":["subdir"],"content_fingerprint":file_hash('1').as_str()}, file]),
            json!([root, {"kind":"directory","path":[".."]}]),
            json!([root, {"kind":"directory","path":["sub/dir"]}]),
            json!([root, {"kind":"directory","path":["leaf"],"content_fingerprint":null}]),
        ];
        for entries in invalid_manifests {
            let mut malformed = wire.clone();
            // A correct digest cannot grant authority to a malformed manifest.
            let canonical = serde_json_canonicalizer::to_vec(&json!({
                "format": "loadout.directory-tree.v1",
                "entries": &entries,
            }))
            .unwrap();
            malformed["effect"]["content_fingerprint"] =
                json!(format!("sha256:{:x}", Sha256::digest(canonical)));
            malformed["effect"]["entries"] = entries;
            assert!(
                decode_known(malformed.clone(), &known.resource_id).is_err(),
                "{malformed}"
            );
        }
        let positional_known = json!([wire["definition_hash"], wire["effect"]]);
        assert!(decode_known(positional_known, &known.resource_id).is_err());
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn directory_copy_known_checks_native_manifest_component_length_before_use() {
        let known = tree("source", '1');
        let persisted = PersistedDirectoryCopyKnown::from_known(&known).unwrap();
        let mut wire = serde_json::to_value(persisted).unwrap();
        let limit = if cfg!(target_os = "macos") { 1023 } else { 255 };
        for (length, valid) in [(limit, true), (limit + 1, false)] {
            let entries = json!([
                {"kind":"directory","path":[]},
                {"kind":"directory","path":["x".repeat(length)]},
            ]);
            let canonical = serde_json_canonicalizer::to_vec(&json!({
                "format": "loadout.directory-tree.v1",
                "entries": &entries,
            }))
            .unwrap();
            wire["effect"]["content_fingerprint"] =
                json!(format!("sha256:{:x}", Sha256::digest(canonical)));
            wire["effect"]["entries"] = entries;
            assert_eq!(
                decode_known(wire.clone(), &known.resource_id).is_ok(),
                valid
            );
        }
    }

    #[test]
    fn directory_copy_action_rejects_inexact_predicates_and_progress_fields() {
        let wire = serde_json::to_value(replacement()).unwrap();
        for (field, value) in [
            ("/precondition/kind", json!("missing")),
            ("/precondition/target_path", json!(path("other").as_path())),
            (
                "/precondition/content_fingerprint",
                wire["final_effect"]["content_fingerprint"].clone(),
            ),
            (
                "/postcondition/target/content_fingerprint",
                wire["old_effect"]["content_fingerprint"].clone(),
            ),
            (
                "/postcondition/temporary/target_path",
                json!(path("other").as_path()),
            ),
            (
                "/temporary/path",
                wire["final_effect"]["target_path"].clone(),
            ),
            ("/temporary/path", json!(path("other/temporary").as_path())),
            (
                "/temporary/predicate/target_path",
                wire["final_effect"]["target_path"].clone(),
            ),
            (
                "/temporary/predicate/content_fingerprint",
                wire["old_effect"]["content_fingerprint"].clone(),
            ),
            ("/old_definition_hash", Value::Null),
            ("/definition_hash", wire["old_definition_hash"].clone()),
            ("/removal_started", json!(true)),
            ("/publication_attempted", json!(true)),
            ("/publication_verified", json!(true)),
            ("/status", json!("resolved")),
            ("/temporary_cleanup_guard", json!("checking")),
            ("/temporary_cleanup_guard", json!("blocked")),
        ] {
            let mut malformed = wire.clone();
            *malformed.pointer_mut(field).unwrap() = value;
            assert!(decode_action(malformed).is_err(), "{field}");
        }
        for field in [
            "old_effect",
            "old_definition_hash",
            "final_effect",
            "definition_hash",
            "temporary",
            "temporary_staged",
            "removal_started",
            "publication_attempted",
            "publication_verified",
            "temporary_cleanup_guard",
        ] {
            let mut malformed = wire.clone();
            malformed.as_object_mut().unwrap().remove(field);
            assert!(decode_action(malformed).is_err(), "{field}");
        }
        let mut unexpected = wire.clone();
        unexpected["temporary"]["extra"] = Value::Null;
        assert!(decode_action(unexpected).is_err());
        let mut unexpected = wire;
        unexpected["old_resource_id"] = Value::Null;
        assert!(decode_action(unexpected).is_err());
    }

    #[test]
    fn recorded_guard_and_progress_require_compatible_status_and_checkpoints() {
        let baseline = serde_json::to_value(replacement()).unwrap();
        for (status, staged, removed, attempted, verified, guard, valid) in [
            ("pending", false, false, false, false, "clear", true),
            ("pending", true, false, false, false, "clear", false),
            ("skipped", true, true, true, false, "checking", false),
            ("running", false, false, false, false, "checking", false),
            ("running", true, false, true, false, "clear", false),
            ("running", true, true, false, true, "checking", false),
            ("running", true, true, true, false, "blocked", false),
            ("running", true, true, true, false, "checking", true),
            ("uncertain", true, true, true, true, "blocked", false),
            ("uncertain", true, true, true, false, "blocked", true),
            ("succeeded", true, true, true, false, "clear", false),
            ("succeeded", true, true, true, true, "blocked", false),
            ("succeeded", true, true, true, true, "checking", true),
            ("failed", true, true, true, true, "clear", false),
            ("failed", true, true, true, false, "blocked", true),
        ] {
            let mut wire = baseline.clone();
            wire["status"] = json!(status);
            wire["temporary_staged"] = json!(staged);
            wire["removal_started"] = json!(removed);
            wire["publication_attempted"] = json!(attempted);
            wire["publication_verified"] = json!(verified);
            wire["temporary_cleanup_guard"] = json!(guard);
            assert_eq!(decode_action(wire.clone()).is_ok(), valid, "{wire}");
        }
    }

    #[test]
    fn directory_copy_transitions_require_running_and_monotonic_progress() {
        use DirectoryCopyTransition::*;

        let mut record = replacement();
        assert!(record.transition(Staged).is_err());
        assert!(record.transition(ArmGuard).is_err());
        record.transition(Running).unwrap();
        for transition in [
            Running,
            Succeeded,
            RemovalStarted,
            PublicationAttempted,
            PublicationVerified,
            ArmGuard,
        ] {
            let before = record.clone();
            assert!(record.transition(transition).is_err(), "{transition:?}");
            assert_eq!(record, before);
        }
        record.transition(Staged).unwrap();
        assert!(record.transition(Staged).is_err());
        assert!(record.transition(PublicationAttempted).is_err());
        record.transition(RemovalStarted).unwrap();
        record.transition(ArmGuard).unwrap();
        assert!(record.transition(ArmGuard).is_err());
        assert!(record.transition(PublicationAttempted).is_err());
        record.transition(ClearGuard).unwrap();
        record.transition(PublicationAttempted).unwrap();
        assert!(record.transition(PublicationVerified).is_err());
        record.transition(ArmGuard).unwrap();
        record.transition(PublicationVerified).unwrap();
        assert!(record.transition(Failed).is_err());
        assert!(record.transition(BlockGuard).is_err());
        record.transition(ClearGuard).unwrap();
        record.transition(Succeeded).unwrap();
        assert_eq!(record.decode().unwrap().status(), ActionStatus::Succeeded);
    }

    #[test]
    fn recovery_can_abandon_an_unstarted_action_without_manufacturing_progress() {
        let mut record = replacement();
        let before = record.decode().unwrap();
        record
            .transition(DirectoryCopyTransition::AbandonUnstarted)
            .unwrap();
        let after = record.decode().unwrap();
        assert_eq!(after.status(), ActionStatus::Failed);
        assert_eq!(after.progress(), before.progress());
        assert_eq!(after.action(), before.action());
    }

    #[test]
    fn tree_guard_blockage_is_atomic_permanent_and_retained_on_recovery() {
        use DirectoryCopyTransition::*;

        let mut record = replacement();
        record.transition(Running).unwrap();
        record.transition(Staged).unwrap();
        record.transition(ArmGuard).unwrap();
        assert!(record.transition(Failed).is_err());
        record.transition(BlockGuard).unwrap();
        let blocked = record.decode().unwrap();
        assert_eq!(blocked.status(), ActionStatus::Uncertain);
        assert_eq!(
            blocked.progress().temporary_cleanup_guard,
            Some(TemporaryCleanupGuard::Blocked)
        );
        for transition in [
            ClearGuard,
            Running,
            RemovalStarted,
            PublicationAttempted,
            Succeeded,
            Failed,
            RecoveredSucceeded,
        ] {
            assert!(record.transition(transition).is_err(), "{transition:?}");
        }
        record.transition(RecoveredFailed).unwrap();
        let failed = record.decode().unwrap();
        assert_eq!(failed.status(), ActionStatus::Failed);
        assert_eq!(failed.progress(), blocked.progress());
    }

    #[test]
    fn withdrawal_requires_started_removal_and_forget_has_no_progress() {
        use DirectoryCopyTransition::*;

        let old = tree("source", '1');
        let mut removal =
            PersistedDirectoryCopyAction::new(&DirectoryCopyAction::Remove(old.clone()), None)
                .unwrap();
        let mut forget =
            PersistedDirectoryCopyAction::new(&DirectoryCopyAction::ForgetMissing(old), None)
                .unwrap();
        removal.transition(Running).unwrap();
        assert!(removal.transition(Succeeded).is_err());
        removal.transition(RemovalStarted).unwrap();
        removal.transition(Uncertain).unwrap();
        removal.transition(RecoveredSucceeded).unwrap();

        forget.transition(Running).unwrap();
        for transition in [
            Staged,
            RemovalStarted,
            PublicationAttempted,
            PublicationVerified,
            ArmGuard,
        ] {
            assert!(forget.transition(transition).is_err(), "{transition:?}");
        }
        forget.transition(Succeeded).unwrap();
        let mut wire = serde_json::to_value(forget).unwrap();
        wire["removal_started"] = json!(false);
        assert!(decode_action(wire).is_err());
    }
}
