use super::*;
use crate::domain::paths::ResolvedPath;
use crate::planner::adoption::{AdoptionEffect, AdoptionProposal};
use crate::state::repository::{
    CommitError, MigrationLockedStateRepository, StateRepository, StateRepositoryError,
};

#[derive(Debug)]
pub(crate) enum AdoptionStateError {
    Lock(StateRepositoryError),
    Read(StateRepositoryError),
    Invalid(TaskDocumentError),
    Changed,
    ActiveOperation,
    Publication(StateRepositoryError),
}

/// Holds the exclusive lifecycle lock and pins the exact pre-adoption state bytes.
pub(crate) struct LockedAdoption {
    directory: ResolvedPath,
    session: MigrationLockedStateRepository,
    source: Option<Vec<u8>>,
    document: TaskStateDocument,
}

impl LockedAdoption {
    pub(crate) fn open(directory: ResolvedPath) -> Result<Self, AdoptionStateError> {
        let session = StateRepository::new(directory.clone())
            .acquire_exclusive_for_task()
            .map_err(|error| match error {
                #[cfg(unix)]
                StateRepositoryError::Commit(CommitError::StateDirectoryAncestorFlush {
                    ..
                }) => AdoptionStateError::Publication(error),
                error => AdoptionStateError::Lock(error),
            })?;
        let source = session
            .read_task_source()
            .map_err(AdoptionStateError::Read)?;
        let document = Self::decode(&directory, source.as_deref())?;
        Ok(Self {
            directory,
            session,
            source,
            document,
        })
    }

    fn decode(
        directory: &ResolvedPath,
        source: Option<&[u8]>,
    ) -> Result<TaskStateDocument, AdoptionStateError> {
        let document = match source {
            Some(bytes) => TaskStateDocument::decode(bytes, directory.as_path())
                .map_err(AdoptionStateError::Invalid)?,
            None => TaskStateDocument::empty_generation(CURRENT_MANAGED_GENERATION),
        };
        if document.operation().is_some() {
            return Err(AdoptionStateError::ActiveOperation);
        }
        Ok(document)
    }

    pub(crate) fn document(&self) -> &TaskStateDocument {
        &self.document
    }

    pub(crate) fn recheck(&self) -> Result<TaskStateDocument, AdoptionStateError> {
        let source = self
            .session
            .read_task_source()
            .map_err(AdoptionStateError::Read)?;
        if source != self.source {
            return Err(AdoptionStateError::Changed);
        }
        Self::decode(&self.directory, source.as_deref())
    }

    pub(crate) fn publish(
        self,
        proposal: &AdoptionProposal,
        mut tasks: BTreeMap<FullyQualifiedResourceId, TaskKnownMember>,
    ) -> Result<(), AdoptionStateError> {
        let build = || {
            let mut candidate = self.document;
            if candidate.operation().is_some() {
                return Err(invalid(
                    "adoption cannot publish during an active operation",
                ));
            }
            let mut topology = candidate.topology()?;
            let additions = proposal.additions();
            let steps = proposal.topology_steps();
            if additions.is_empty() || additions.len() != steps.len() {
                return Err(invalid("adoption additions and topology authority differ"));
            }
            for (addition, (authority, delta)) in additions.iter().zip(steps) {
                let id = addition.resource_id();
                let member = match addition {
                    AdoptionEffect::File(file) => ResourceMember::File(
                        PersistedKnownResource::from_known(file)
                            .map_err(|_| invalid("cannot encode adopted file Known"))?,
                    ),
                    AdoptionEffect::DirectoryCopy(tree) => {
                        ResourceMember::DirectoryCopy(encode_directory_copy_known(tree)?)
                    }
                    AdoptionEffect::Task(_) => {
                        let member = tasks
                            .remove(id)
                            .filter(|member| {
                                member.effect.origin == TaskKnownOrigin::Adoption
                                    && proposal
                                        .task_definition_hash(id)
                                        .is_some_and(|hash| hash.as_str() == member.definition_hash)
                            })
                            .ok_or_else(|| invalid("adopted task Known evidence is absent"))?;
                        ResourceMember::Task(Box::new(member))
                    }
                };
                if candidate
                    .resources
                    .insert(id.as_str().to_owned(), member)
                    .is_some()
                {
                    return Err(invalid("adoption would replace an existing Known member"));
                }
                topology = topology
                    .transition(authority, delta)
                    .map_err(|_| invalid("unauthorized adoption topology delta"))?;
            }
            if !tasks.is_empty() || &topology != proposal.topology() {
                return Err(invalid(
                    "adoption candidate differs from the authorized batch",
                ));
            }
            candidate.applied_lifecycle_topology = PersistedTopology::from_topology(&topology);
            candidate.encode(self.directory.as_path())
        };
        let bytes = build().map_err(AdoptionStateError::Invalid)?;
        self.session
            .publish_adoption_candidate(self.source.as_deref(), &bytes, |reopened| {
                TaskStateDocument::decode(reopened, self.directory.as_path())
                    .map(|_| ())
                    .map_err(|error| error.to_string())
            })
            .map_err(|error| match error {
                StateRepositoryError::Commit(CommitError::TaskSourceChanged { .. }) => {
                    AdoptionStateError::Changed
                }
                error => AdoptionStateError::Publication(error),
            })
    }
}
