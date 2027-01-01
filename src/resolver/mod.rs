//! Profile discovery, composition, path binding, and static validation.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::declaration::environment_config::EnvironmentConfig;
use crate::declaration::profile::{
    FileKind, FileOperation, ParameterValue, ProfileDeclaration, ProfileGeneration,
    ProfileParseError, ValueOrReference, parse_kind, parse_operation,
};
use crate::domain::desired::{
    ResolvedDesired, ResolvedDesiredError, ResolvedOrchestration, ResolvedResource,
    ResolvedResourceOrchestration, ResolvedStage,
};
use crate::domain::directory_link::ResolvedDirectoryLink;
use crate::domain::file_copy::{ContentFingerprint, ResolvedFileCopy};
use crate::domain::file_link::{ResolvedFileLink, ResolvedFileLinkError};
use crate::domain::ids::{
    FullyQualifiedResourceId, IdentifierError, InstanceNamespace, ProfileId, ResourceId, StoreId,
};
use crate::domain::paths::{
    ResolvedPath, ResolvedPathError, SourceRelativePath, has_windows_drive_prefix,
};
use crate::filesystem::is_link_or_reparse_point;
use crate::inspection::source::{
    PhysicalStoreRoot, SourceVerificationError, VerifiedDirectorySource, VerifiedSource,
    resolve_store_root, verify_directory_source_for_execution, verify_regular_source,
};

#[allow(dead_code)]
pub(crate) mod claims;
#[allow(dead_code)]
pub(crate) mod directory_copy;
mod task;
use task::{BoundTaskUpdate, ResolvedTaskInput};
pub(crate) use task::{PinnedTaskUpdate, TaskSourceProof, TaskSourceRole};

/// Canonical Desired state and the source proofs needed to execute it safely.
///
/// The planner receives only `desired`. The accompanying source proofs remain outside the planner boundary, but retain the physical store-root and relative-path facts needed for the executor's immediate recheck.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ResolvedApplyInput {
    desired: ResolvedDesired,
    checked_instances: Vec<String>,
    verified_sources: BTreeMap<FullyQualifiedResourceId, VerifiedSource>,
    verified_directory_sources: BTreeMap<FullyQualifiedResourceId, VerifiedDirectorySource>,
    verified_task_sources: BTreeMap<FullyQualifiedResourceId, Vec<TaskSourceProof>>,
    task_updates: BTreeMap<FullyQualifiedResourceId, BoundTaskUpdate>,
    task_artifact_exclusions: Vec<ResolvedPath>,
}

impl ResolvedApplyInput {
    /// Returns the canonical Desired input for inspection and pure planning.
    pub(crate) fn desired(&self) -> &ResolvedDesired {
        &self.desired
    }

    pub(crate) fn checked_instances(&self) -> &[String] {
        &self.checked_instances
    }

    /// Returns the source proofs keyed by the resource identities they support.
    pub(crate) fn verified_sources(&self) -> &BTreeMap<FullyQualifiedResourceId, VerifiedSource> {
        &self.verified_sources
    }
    pub(crate) fn verified_directory_sources(
        &self,
    ) -> &BTreeMap<FullyQualifiedResourceId, VerifiedDirectorySource> {
        &self.verified_directory_sources
    }
    pub(crate) fn verified_task_sources(
        &self,
    ) -> &BTreeMap<FullyQualifiedResourceId, Vec<TaskSourceProof>> {
        &self.verified_task_sources
    }

    #[cfg(test)]
    pub(crate) fn task_update_ids(&self) -> impl Iterator<Item = &FullyQualifiedResourceId> {
        self.task_updates.keys()
    }

    pub(crate) fn pin_task_update(
        &self,
        resource_id: &FullyQualifiedResourceId,
    ) -> Result<Option<PinnedTaskUpdate>, ResolverError> {
        self.task_updates
            .get(resource_id)
            .map(|update| update.pin(resource_id))
            .transpose()
    }

    pub(crate) fn task_artifact_exclusions(&self) -> impl Iterator<Item = &Path> {
        self.task_artifact_exclusions
            .iter()
            .map(ResolvedPath::as_path)
            .chain(
                self.desired
                    .variants()
                    .iter()
                    .filter_map(|resource| resource.target_path().map(ResolvedPath::as_path)),
            )
    }

    pub(crate) fn extend_task_artifact_exclusions(
        &mut self,
        paths: impl IntoIterator<Item = ResolvedPath>,
    ) {
        self.task_artifact_exclusions.extend(paths);
    }

    fn into_desired(self) -> ResolvedDesired {
        self.desired
    }

    #[cfg(test)]
    pub(crate) fn new_for_test(
        desired: ResolvedDesired,
        verified_sources: BTreeMap<FullyQualifiedResourceId, VerifiedSource>,
    ) -> Self {
        Self {
            desired,
            checked_instances: Vec::new(),
            verified_sources,
            verified_directory_sources: BTreeMap::new(),
            verified_task_sources: BTreeMap::new(),
            task_updates: BTreeMap::new(),
            task_artifact_exclusions: Vec::new(),
        }
    }
}

/// Immutable machine paths required to bind one environment configuration.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ResolverContext {
    home_directory: ResolvedPath,
    runtime_config_path: ResolvedPath,
    environment_config_path: ResolvedPath,
    state_directory: ResolvedPath,
}

impl ResolverContext {
    pub(crate) fn home_directory(&self) -> &ResolvedPath {
        &self.home_directory
    }
    pub(crate) fn state_directory(&self) -> &ResolvedPath {
        &self.state_directory
    }
    pub(crate) fn environment_config_path(&self) -> &ResolvedPath {
        &self.environment_config_path
    }

    /// Creates a context from already selected, absolute control paths.
    pub(crate) fn new(
        home_directory: PathBuf,
        runtime_config_path: PathBuf,
        environment_config_path: PathBuf,
        state_directory: PathBuf,
    ) -> Result<Self, ResolvedPathError> {
        Ok(Self {
            home_directory: ResolvedPath::new(home_directory)?,
            runtime_config_path: ResolvedPath::new(runtime_config_path)?,
            environment_config_path: ResolvedPath::new(environment_config_path)?,
            state_directory: ResolvedPath::new(state_directory)?,
        })
    }
}

/// Discovers every root and validates store definitions for validate-all, even when discovery finds no profiles. This never observes managed targets.
pub(crate) fn discovered_roots(
    context: &ResolverContext,
    environment: &EnvironmentConfig,
) -> Result<Vec<ProfileId>, ResolverError> {
    discovered_roots_for_generation(context, environment, ProfileGeneration::Current)
}

pub(crate) fn discovered_roots_for_generation(
    context: &ResolverContext,
    environment: &EnvironmentConfig,
    generation: ProfileGeneration,
) -> Result<Vec<ProfileId>, ResolverError> {
    let profiles = discover_profiles_for_generation(context, environment, true, generation)?;
    resolve_stores(context, environment)?;
    Ok(profiles
        .into_iter()
        .filter_map(|(id, profile)| profile.declaration.parameters().is_empty().then_some(id))
        .collect())
}

/// One strictly parsed portable profile declaration for read-only inspection.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct DeclaredProfile {
    id: ProfileId,
    includes: Vec<String>,
    resources: Vec<DeclaredFileLink>,
    task_ids: Vec<ResourceId>,
}

impl DeclaredProfile {
    /// The validated profile identity.
    pub(crate) fn id(&self) -> &ProfileId {
        &self.id
    }

    /// Included profile IDs in declaration order.
    pub(crate) fn includes(&self) -> &[String] {
        &self.includes
    }

    pub(crate) fn task_ids(&self) -> &[ResourceId] {
        &self.task_ids
    }

    /// File-link declarations in resource-ID order.
    pub(crate) fn resources(&self) -> &[DeclaredFileLink] {
        &self.resources
    }
}

/// One strictly parsed file-link declaration before store and path binding.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct DeclaredFileLink {
    resource_id: ResourceId,
    kind: FileKind,
    operation: FileOperation,
    store_id: String,
    source_path: String,
    target_path: String,
    kind_value: DeclaredPropertyValue,
    operation_value: DeclaredPropertyValue,
    target_value: DeclaredPropertyValue,
}

/// One resource property as written in a declaration-only inspection result.
///
/// References remain unbound here because profile inspection does not select an instance.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum DeclaredPropertyValue {
    Literal(String),
    Reference { parameter: String },
}

impl DeclaredPropertyValue {
    fn from_value_or_reference(value: &ValueOrReference) -> Self {
        match value {
            ValueOrReference::Value(ParameterValue::String(value)) => Self::Literal(value.clone()),
            ValueOrReference::Value(_) => Self::Literal("<non-string>".to_owned()),
            ValueOrReference::Reference(parameter) => Self::Reference {
                parameter: parameter.clone(),
            },
        }
    }

    fn presentation(&self) -> String {
        match self {
            Self::Literal(value) => value.clone(),
            Self::Reference { parameter } => format!("{{ parameter: {parameter} }}"),
        }
    }
}

impl DeclaredFileLink {
    /// The validated resource ID within its declaring profile.
    pub(crate) fn resource_id(&self) -> &ResourceId {
        &self.resource_id
    }

    /// The declared closed resource kind.
    pub(crate) fn kind(&self) -> FileKind {
        self.kind
    }

    /// The declared closed materialization operation.
    pub(crate) fn operation(&self) -> FileOperation {
        self.operation
    }

    /// The raw store ID declaration.
    pub(crate) fn store_id(&self) -> &str {
        &self.store_id
    }

    /// The raw store-relative source-path declaration.
    pub(crate) fn source_path(&self) -> &str {
        &self.source_path
    }

    /// The raw target-path declaration.
    pub(crate) fn target_path(&self) -> &str {
        &self.target_path
    }

    /// The declared kind before instance-scoped reference binding and semantic validation.
    pub(crate) fn kind_value(&self) -> &DeclaredPropertyValue {
        &self.kind_value
    }

    /// The declared operation before instance-scoped reference binding and semantic validation.
    pub(crate) fn operation_value(&self) -> &DeclaredPropertyValue {
        &self.operation_value
    }

    /// The declared target before instance-scoped reference binding and path validation.
    pub(crate) fn target_value(&self) -> &DeclaredPropertyValue {
        &self.target_value
    }
}

/// Discovers and strictly parses profile declarations without resolving includes, stores, sources, or targets.
#[cfg(test)]
pub(crate) fn declared_profiles(
    context: &ResolverContext,
    environment: &EnvironmentConfig,
) -> Result<Vec<DeclaredProfile>, ResolverError> {
    declared_profiles_for_generation(context, environment, ProfileGeneration::Current)
}

pub(crate) fn declared_profiles_for_generation(
    context: &ResolverContext,
    environment: &EnvironmentConfig,
    generation: ProfileGeneration,
) -> Result<Vec<DeclaredProfile>, ResolverError> {
    discover_profiles_for_generation(context, environment, true, generation)?
        .into_values()
        .map(|profile| {
            let resources = profile
                .declaration
                .resources()
                .map(|(raw_resource_id, resource)| {
                    let resource_id =
                        ResourceId::parse(raw_resource_id.to_owned()).map_err(|source| {
                            ResolverError::InvalidIdentifier {
                                role: "resource ID",
                                value: raw_resource_id.to_owned(),
                                source,
                            }
                        })?;
                    let properties = resource.properties();
                    let kind_value =
                        DeclaredPropertyValue::from_value_or_reference(properties.kind());
                    let operation_value =
                        DeclaredPropertyValue::from_value_or_reference(properties.operation());
                    let target_value =
                        DeclaredPropertyValue::from_value_or_reference(properties.target());
                    Ok(DeclaredFileLink {
                        resource_id,
                        // Rendering currently has a closed literal presentation.
                        // The raw values below retain references, while resolution owns their type and closed-enum validation.
                        kind: match &kind_value {
                            DeclaredPropertyValue::Literal(value) => {
                                parse_kind(value).unwrap_or(FileKind::File)
                            }
                            DeclaredPropertyValue::Reference { .. } => FileKind::File,
                        },
                        operation: match &operation_value {
                            DeclaredPropertyValue::Literal(value) => {
                                parse_operation(value).unwrap_or(FileOperation::Link)
                            }
                            DeclaredPropertyValue::Reference { .. } => FileOperation::Link,
                        },
                        store_id: properties.source().store().to_owned(),
                        source_path: DeclaredPropertyValue::from_value_or_reference(
                            properties.source().path(),
                        )
                        .presentation(),
                        target_path: target_value.presentation(),
                        kind_value,
                        operation_value,
                        target_value,
                    })
                })
                .collect::<Result<Vec<_>, ResolverError>>()?;
            Ok(DeclaredProfile {
                id: ProfileId::parse(profile.declaration.id().to_owned())
                    .expect("discovered profiles have validated IDs"),
                includes: profile
                    .declaration
                    .includes()
                    .iter()
                    .map(|include| include.id().to_owned())
                    .collect(),
                resources,
                task_ids: profile
                    .declaration
                    .task_resources()
                    .map(|(id, _)| ResourceId::parse(id.to_owned()))
                    .collect::<Result<_, _>>()
                    .map_err(|source| ResolverError::InvalidIdentifier {
                        role: "task resource ID",
                        value: profile.declaration.id().to_owned(),
                        source,
                    })?,
            })
        })
        .collect()
}

/// Strictly discovers the complete profile inventory without resolving stores, sources, or targets.
/// Normal lifecycle callers use this as their schema barrier before any state or resource access.
pub(crate) fn validate_current_profile_schemas(
    context: &ResolverContext,
    environment: &EnvironmentConfig,
) -> Result<(), ResolverError> {
    discover_profiles(context, environment).map(|_| ())
}

/// Validates a migration candidate inventory through normal composition and safe path binding without reading final sources or targets.
pub(crate) fn validate_migration_inventory(
    context: &ResolverContext,
    environment: &EnvironmentConfig,
    declarations: &BTreeMap<ProfileId, (ProfileDeclaration, PathBuf)>,
    target_generation: u32,
    default_profile: Option<&str>,
) -> Result<(), ResolverError> {
    validate_migration_inventory_for_generation(
        context,
        environment,
        declarations,
        target_generation,
        default_profile,
        &BTreeSet::new(),
    )
}

pub(crate) fn validate_directory_copy_migration_inventory(
    context: &ResolverContext,
    environment: &EnvironmentConfig,
    declarations: &BTreeMap<ProfileId, (ProfileDeclaration, PathBuf)>,
    default_profile: Option<&str>,
    schema_eight_profiles: &BTreeSet<ProfileId>,
    target_generation: u32,
) -> Result<(), ResolverError> {
    validate_migration_inventory_for_generation(
        context,
        environment,
        declarations,
        target_generation,
        default_profile,
        schema_eight_profiles,
    )
}

fn validate_migration_inventory_for_generation(
    context: &ResolverContext,
    environment: &EnvironmentConfig,
    declarations: &BTreeMap<ProfileId, (ProfileDeclaration, PathBuf)>,
    target_generation: u32,
    default_profile: Option<&str>,
    schema_eight_profiles: &BTreeSet<ProfileId>,
) -> Result<(), ResolverError> {
    let profiles = declarations
        .iter()
        .map(|(id, (declaration, path))| {
            Ok((
                id.clone(),
                DiscoveredProfile {
                    declared_path: path.clone(),
                    declaration: declaration.clone(),
                    file_path: ResolvedPath::new(path.clone())
                        .map_err(ResolverError::InvalidPath)?,
                },
            ))
        })
        .collect::<Result<BTreeMap<_, _>, ResolverError>>()?;
    let mut covered = BTreeSet::new();
    let mut valid_roots = BTreeSet::new();
    for (root, profile) in &profiles {
        if !profile.declaration.parameters().is_empty() {
            continue;
        }
        if target_generation >= 6 && !can_be_migration_root(&profile.declaration) {
            if default_profile == Some(root.as_str()) {
                return Err(ResolverError::InvalidMigrationCandidate {
                    root: root.clone(),
                    reason: "its own phase references require a parent root phase mapping"
                        .to_owned(),
                });
            }
            continue;
        }
        let result = (|| -> Result<Vec<ResolvedInstance>, ResolverError> {
            let instances = compose_instances(root, &profiles)?;
            if target_generation >= 8 {
                let generation = if target_generation == 8 {
                    ProfileGeneration::SchemaEight
                } else {
                    ProfileGeneration::Current
                };
                let declarations = bind_declarations(
                    context,
                    environment,
                    Some(root.as_str()),
                    profiles.clone(),
                    generation,
                    false,
                )?;
                directory_copy::validate_target_claims(&declarations.claim_context(context)?)?;
                // Bind file Sources and validate Task bindings without observing trees or launching Tasks.
                let (_, resources, _, _, _, _) = resolve_bound_inputs(
                    context,
                    declarations,
                    StoreInventory::ReferencedForDirectoryCopy,
                    TaskResolution::Migration,
                )?;
                let schema_eight_instances = instances
                    .iter()
                    .filter(|instance| schema_eight_profiles.contains(&instance.definition))
                    .map(|instance| instance.name.as_str())
                    .collect::<BTreeSet<_>>();
                for resource in resources {
                    if resource.effect == FileEffect::DirectoryCopy {
                        let id = resource.resource_id.as_str();
                        if !id
                            .match_indices('/')
                            .any(|(end, _)| schema_eight_instances.contains(&id[..end]))
                        {
                            return Err(ResolverError::InvalidMigrationCandidate {
                                root: root.clone(),
                                reason: format!(
                                    "legacy profile bindings resolve {id} to directory copy, which requires a schema-8 declaration or binding"
                                ),
                            });
                        }
                        crate::domain::directory_copy::DirectoryCopyDefinition::new(
                            resource.source_path,
                            resource.target_path,
                        )
                        .map_err(ResolverError::InvalidDirectoryCopyDefinition)?;
                    }
                }
                return Ok(instances);
            }
            resolve_orchestration(&instances, &profiles)?;
            let protected_store_paths = if target_generation >= 6 {
                let stores = resolve_stores(context, environment)?;
                let protected_paths = ProtectedPaths::new(
                    context,
                    profiles
                        .values()
                        .map(|profile| profile.file_path.clone())
                        .collect(),
                )?;
                Some((stores, protected_paths))
            } else {
                None
            };
            let mut targets = BTreeMap::new();
            for instance in &instances {
                for (local_id, resource) in profiles[&instance.definition].declaration.resources() {
                    let local_id = ResourceId::parse(local_id.to_owned()).map_err(|source| {
                        ResolverError::InvalidIdentifier {
                            role: "resource ID",
                            value: local_id.to_owned(),
                            source,
                        }
                    })?;
                    let resource_id =
                        FullyQualifiedResourceId::in_instance(&instance.name, &local_id);
                    let properties = resource.properties();
                    let kind = parse_kind(&resolve_string(
                        properties.kind(),
                        instance,
                        profiles[&instance.definition].declaration.id(),
                        "kind",
                    )?)
                    .ok_or_else(|| ResolverError::InvalidPropertyValue {
                        defining_profile: profiles[&instance.definition]
                            .declaration
                            .id()
                            .to_owned(),
                        instance: instance.name.to_string(),
                        property: "kind",
                        reason: "must be file or directory",
                    })?;
                    let operation = parse_operation(&resolve_string(
                        properties.operation(),
                        instance,
                        profiles[&instance.definition].declaration.id(),
                        "operation",
                    )?)
                    .ok_or_else(|| ResolverError::InvalidPropertyValue {
                        defining_profile: profiles[&instance.definition]
                            .declaration
                            .id()
                            .to_owned(),
                        instance: instance.name.to_string(),
                        property: "operation",
                        reason: "must be link or copy",
                    })?;
                    if kind == FileKind::Directory && operation == FileOperation::Copy {
                        return Err(ResolverError::InvalidPropertyValue {
                            defining_profile: profiles[&instance.definition]
                                .declaration
                                .id()
                                .to_owned(),
                            instance: instance.name.to_string(),
                            property: "operation",
                            reason: "directory resources support only operation: link",
                        });
                    }
                    let source_path = parse_source_path(&resolve_string(
                        properties.source().path(),
                        instance,
                        profiles[&instance.definition].declaration.id(),
                        "source.path",
                    )?)?;
                    let raw_target = resolve_string(
                        properties.target(),
                        instance,
                        profiles[&instance.definition].declaration.id(),
                        "target",
                    )?;
                    let target = bind_target_path(&raw_target, context)?;
                    if let Some((stores, protected_paths)) = &protected_store_paths {
                        let store_id = StoreId::parse(properties.source().store().to_owned())
                            .map_err(|source| ResolverError::InvalidIdentifier {
                                role: "store ID",
                                value: properties.source().store().to_owned(),
                                source,
                            })?;
                        let store =
                            stores
                                .get(&store_id)
                                .ok_or_else(|| ResolverError::MissingStore {
                                    resource_id: resource_id.clone(),
                                    store_id,
                                })?;
                        bind_source_path(&store.root, &source_path)?;
                        protected_paths.ensure_target_allowed(&target, stores)?;
                    }
                    if let Some(first_resource_id) =
                        targets.insert(target.clone(), resource_id.clone())
                    {
                        return Err(ResolverError::InvalidDesired(
                            ResolvedDesiredError::DuplicateTarget {
                                target_path: target,
                                first_resource_id,
                                duplicate_resource_id: resource_id,
                            },
                        ));
                    }
                }
                if target_generation == 7 {
                    let stores = &protected_store_paths
                        .as_ref()
                        .expect("target 7 has store validation")
                        .0;
                    for (local_id, resource) in
                        profiles[&instance.definition].declaration.task_resources()
                    {
                        let local_id =
                            ResourceId::parse(local_id.to_owned()).map_err(|source| {
                                ResolverError::InvalidIdentifier {
                                    role: "resource ID",
                                    value: local_id.to_owned(),
                                    source,
                                }
                            })?;
                        let resource_id =
                            FullyQualifiedResourceId::in_instance(&instance.name, &local_id);
                        task::validate_migration_task(
                            &resource_id,
                            resource.properties(),
                            instance,
                            context,
                            &mut |id, resource_id| {
                                stores
                                    .get(id)
                                    .map(|store| store.root.clone())
                                    .ok_or_else(|| ResolverError::MissingStore {
                                        resource_id: resource_id.clone(),
                                        store_id: id.clone(),
                                    })
                            },
                        )?;
                    }
                }
            }
            Ok(instances)
        })();
        match result {
            Ok(instances) => {
                valid_roots.insert(root.clone());
                covered.extend(instances.into_iter().map(|instance| instance.definition));
            }
            Err(ResolverError::InvalidOrchestrationReference {
                relation: "resource stage",
                reason: "does not name a root phase",
                ..
            }) if target_generation >= 6 && default_profile != Some(root.as_str()) => {
                // This profile needs a phase supplied by an enclosing root.
                continue;
            }
            Err(error @ ResolverError::InvalidMigrationCandidate { .. }) => return Err(error),
            Err(error) if target_generation >= 6 => {
                return Err(ResolverError::InvalidMigrationCandidate {
                    root: root.clone(),
                    reason: error.to_string(),
                });
            }
            Err(error) => return Err(error),
        }
    }
    if target_generation >= 6 {
        if let Some(default) = default_profile {
            let id = ProfileId::parse(default.to_owned()).map_err(|source| {
                ResolverError::InvalidIdentifier {
                    role: "default profile ID",
                    value: default.to_owned(),
                    source,
                }
            })?;
            if !valid_roots.contains(&id) {
                return Err(ResolverError::InvalidMigrationCandidate {
                    root: id,
                    reason: "the default profile is not a valid selected root".to_owned(),
                });
            }
        }
        let uncovered = profiles
            .keys()
            .filter(|id| !covered.contains(*id))
            .cloned()
            .collect::<Vec<_>>();
        if !uncovered.is_empty() {
            return Err(ResolverError::UncoveredMigrationProfiles {
                profiles: uncovered,
            });
        }
    }
    Ok(())
}

/// A child may rely on a phase supplied by an including root, so it is not a root candidate.
fn can_be_migration_root(profile: &ProfileDeclaration) -> bool {
    let phases = profile
        .stages()
        .map(|(name, _)| name)
        .collect::<BTreeSet<_>>();
    profile
        .includes()
        .iter()
        .all(|include| include.stage().is_none_or(|stage| phases.contains(stage)))
        && profile
            .all_resource_orchestration()
            .all(|(_, stage, _)| stage.is_none_or(|stage| phases.contains(stage)))
}

/// Resolves every declared local-store root for a read-only configuration view.
pub(crate) fn resolved_store_paths(
    context: &ResolverContext,
    environment: &EnvironmentConfig,
) -> Result<Vec<(String, ResolvedPath)>, ResolverError> {
    Ok(resolve_stores(context, environment)?
        .into_iter()
        .map(|(id, store)| (id.to_string(), store.root.as_path().clone()))
        .collect())
}

/// Resolves one selected root profile to canonical Desired resources.
///
/// File links permit an absent final source, while copies and directory links verify the source required by their definitions.
pub(crate) fn resolve(
    context: &ResolverContext,
    environment: &EnvironmentConfig,
    selected_root_profile: Option<&str>,
) -> Result<ResolvedDesired, ResolverError> {
    resolve_desired_input(context, environment, selected_root_profile, false)
}

#[cfg(test)]
pub(crate) fn resolve_for_inspection(
    context: &ResolverContext,
    environment: &EnvironmentConfig,
    selected_root_profile: Option<&str>,
) -> Result<ResolvedDesired, ResolverError> {
    resolve_desired_input(context, environment, selected_root_profile, true)
}

fn resolve_desired_input(
    context: &ResolverContext,
    environment: &EnvironmentConfig,
    selected_root_profile: Option<&str>,
    include_tasks: bool,
) -> Result<ResolvedDesired, ResolverError> {
    let (root_profile, resources, tasks, orchestration, _, _) =
        resolve_resource_inputs(context, environment, selected_root_profile, include_tasks)?;
    let mut resources = resources
        .into_iter()
        .map(|resource| {
            resolve_file_resource(resource, FileResolutionMode::Desired)
                .map(|(resource, _)| resource)
        })
        .collect::<Result<Vec<_>, _>>()?;
    resources.extend(tasks.into_iter().map(|task| task.resource.into()));
    ResolvedDesired::new(root_profile, resources)
        .map(|desired| desired.with_orchestration(orchestration))
        .map_err(ResolverError::InvalidDesired)
}

/// Resolves one selected root profile and retains the verified source facts required by a later non-dry-run apply.
///
/// This also verifies file-link sources and still does not inspect managed targets or mutate state.
pub(crate) fn resolve_for_apply(
    context: &ResolverContext,
    environment: &EnvironmentConfig,
    selected_root_profile: Option<&str>,
) -> Result<ResolvedApplyInput, ResolverError> {
    resolve_for_apply_impl(context, environment, selected_root_profile, false)
}

fn resolve_for_apply_impl(
    context: &ResolverContext,
    environment: &EnvironmentConfig,
    selected_root_profile: Option<&str>,
    allow_tasks: bool,
) -> Result<ResolvedApplyInput, ResolverError> {
    let (
        root_profile,
        resources,
        tasks,
        orchestration,
        checked_instances,
        task_artifact_exclusions,
    ) = resolve_resource_inputs(context, environment, selected_root_profile, allow_tasks)?;
    build_apply_input(
        root_profile,
        resources
            .into_iter()
            .map(|resource| resolve_file_resource(resource, FileResolutionMode::Apply)),
        tasks,
        orchestration,
        checked_instances,
        task_artifact_exclusions,
    )
}

fn build_apply_input(
    root_profile: ProfileId,
    resources: impl IntoIterator<
        Item = Result<(ResolvedResource, Option<FileSourceProof>), ResolverError>,
    >,
    tasks: Vec<ResolvedTaskInput>,
    orchestration: ResolvedOrchestration,
    checked_instances: Vec<String>,
    task_artifact_exclusions: Vec<ResolvedPath>,
) -> Result<ResolvedApplyInput, ResolverError> {
    let mut resolved_resources = Vec::new();
    let mut verified_sources = BTreeMap::new();
    let mut verified_directory_sources = BTreeMap::new();
    let mut verified_task_sources = BTreeMap::new();
    let mut task_updates = BTreeMap::new();
    for resource in resources {
        let (resolved, proof) = resource?;
        match proof {
            Some(FileSourceProof::Regular(source)) => {
                verified_sources.insert(resolved.resource_id().clone(), source);
            }
            Some(FileSourceProof::Directory(source)) => {
                verified_directory_sources.insert(resolved.resource_id().clone(), source);
            }
            None => {}
        }
        resolved_resources.push(resolved);
    }
    for task in tasks {
        verified_task_sources.insert(task.resource.resource_id().clone(), task.proofs);
        if let Some(update) = task.update {
            task_updates.insert(task.resource.resource_id().clone(), update);
        }
        resolved_resources.push(task.resource.into());
    }
    let desired = ResolvedDesired::new(root_profile, resolved_resources)
        .map(|desired| desired.with_orchestration(orchestration))
        .map_err(ResolverError::InvalidDesired)?;
    Ok(ResolvedApplyInput {
        desired,
        checked_instances,
        verified_sources,
        verified_directory_sources,
        verified_task_sources,
        task_updates,
        task_artifact_exclusions,
    })
}

/// Resolves a selected root and verifies its file and task sources without executing resources.
pub(crate) fn resolve_with_tasks(
    context: &ResolverContext,
    environment: &EnvironmentConfig,
    selected_root_profile: Option<&str>,
) -> Result<ResolvedApplyInput, ResolverError> {
    resolve_for_apply_impl(context, environment, selected_root_profile, true)
}

pub(crate) use crate::domain::desired::FileEffect;

struct BoundFileResource {
    resource_id: FullyQualifiedResourceId,
    effect: FileEffect,
    source_path: ResolvedPath,
    target_path: ResolvedPath,
    store_root: PhysicalStoreRoot,
    source_components: SourceRelativePath,
}

#[derive(Clone, Copy)]
enum FileResolutionMode {
    Desired,
    Apply,
}

enum FileSourceProof {
    Regular(VerifiedSource),
    Directory(VerifiedDirectorySource),
}

fn resolve_file_resource(
    resource: BoundFileResource,
    mode: FileResolutionMode,
) -> Result<(ResolvedResource, Option<FileSourceProof>), ResolverError> {
    let BoundFileResource {
        resource_id,
        effect,
        source_path,
        target_path,
        store_root,
        source_components,
    } = resource;
    let source_error = |source| ResolverError::SourceVerification {
        resource_id: resource_id.clone(),
        source,
    };

    match effect {
        FileEffect::Link => {
            let proof = match mode {
                FileResolutionMode::Desired => None,
                FileResolutionMode::Apply => Some(
                    verify_regular_source(&store_root, &source_components).map_err(source_error)?,
                ),
            };
            let source_path = proof
                .as_ref()
                .map_or(source_path, |source| source.path().clone());
            let resolved = ResolvedFileLink::new(resource_id, source_path, target_path)
                .map_err(ResolverError::InvalidResolvedFileLink)?;
            Ok((
                ResolvedResource::FileLink(resolved),
                proof.map(FileSourceProof::Regular),
            ))
        }
        FileEffect::Copy => {
            let source =
                verify_regular_source(&store_root, &source_components).map_err(source_error)?;
            let fingerprint = content_fingerprint(source.path())?;
            let resolved =
                ResolvedFileCopy::new(resource_id, source.path().clone(), target_path, fingerprint)
                    .map_err(ResolverError::InvalidResolvedFileCopy)?;
            Ok((
                ResolvedResource::FileCopy(resolved),
                Some(FileSourceProof::Regular(source)),
            ))
        }
        FileEffect::DirectoryCopy => Err(ResolverError::UnsupportedFileOperation {
            resource_id,
            operation: "directory copy",
        }),
        FileEffect::DirectoryLink => {
            let source = verify_directory_source_for_execution(&store_root, &source_components)
                .map_err(source_error)?;
            let resolved =
                ResolvedDirectoryLink::new(resource_id, source.path().clone(), target_path)
                    .map_err(ResolverError::InvalidResolvedDirectoryLink)?;
            Ok((
                ResolvedResource::DirectoryLink(resolved),
                Some(FileSourceProof::Directory(source)),
            ))
        }
    }
}

fn content_fingerprint(path: &ResolvedPath) -> Result<ContentFingerprint, ResolverError> {
    let bytes = fs::read(path.as_path()).map_err(|source| ResolverError::ReadCopySource {
        path: path.clone(),
        source,
    })?;
    ContentFingerprint::parse(format!("sha256:{:x}", Sha256::digest(bytes)))
        .map_err(ResolverError::InvalidContentFingerprint)
}

type ResolvedResourceInputs = (
    ProfileId,
    Vec<BoundFileResource>,
    Vec<ResolvedTaskInput>,
    ResolvedOrchestration,
    Vec<String>,
    Vec<ResolvedPath>,
);

fn resolve_resource_inputs(
    context: &ResolverContext,
    environment: &EnvironmentConfig,
    selected_root_profile: Option<&str>,
    allow_tasks: bool,
) -> Result<ResolvedResourceInputs, ResolverError> {
    let profiles = discover_profiles_impl(context, environment, allow_tasks)?;
    bind_resource_inputs(
        context,
        environment,
        selected_root_profile,
        profiles,
        ProfileGeneration::Current,
    )
}

fn bind_resource_inputs(
    context: &ResolverContext,
    environment: &EnvironmentConfig,
    selected_root_profile: Option<&str>,
    profiles: BTreeMap<ProfileId, DiscoveredProfile>,
    generation: ProfileGeneration,
) -> Result<ResolvedResourceInputs, ResolverError> {
    let declarations = bind_declarations(
        context,
        environment,
        selected_root_profile,
        profiles,
        generation,
        false,
    )?;
    resolve_bound_inputs(
        context,
        declarations,
        StoreInventory::All,
        TaskResolution::Runtime,
    )
}

enum StoreInventory {
    All,
    ReferencedForDirectoryCopy,
}

enum TaskResolution {
    Runtime,
    Migration,
}

fn resolve_bound_inputs(
    context: &ResolverContext,
    declarations: DeclarationInputs,
    store_inventory: StoreInventory,
    task_resolution: TaskResolution,
) -> Result<ResolvedResourceInputs, ResolverError> {
    let DeclarationInputs {
        root_profile,
        resources,
        tasks,
        checked_instances,
        orchestration,
        stores,
        protected_paths,
        ..
    } = declarations;
    // Existing file effects and Task artifacts keep exclusions against every configured store.
    let verify_store_inventory = matches!(store_inventory, StoreInventory::All)
        || !tasks.is_empty()
        || resources
            .iter()
            .any(|resource| resource.effect != FileEffect::DirectoryCopy);
    let referenced = resources
        .iter()
        .map(|resource| &resource.store_id)
        .collect::<BTreeSet<_>>();
    let physical_stores = stores
        .iter()
        .filter(|(id, _)| verify_store_inventory || referenced.contains(id))
        .map(|(id, path)| {
            let store = verify_bound_store(id, path)?;
            Ok((id.clone(), store))
        })
        .collect::<Result<BTreeMap<_, _>, ResolverError>>()?;
    let resources = resources
        .into_iter()
        .map(|resource| {
            let FileDeclarationInput {
                resource_id,
                effect,
                target_path,
                store_id,
                source_components,
            } = resource;
            protected_paths.ensure_target_allowed(&target_path, &physical_stores)?;
            let store = &physical_stores[&store_id];
            let source_path = bind_source_path(&store.root, &source_components)?;
            if source_path == target_path {
                return Err(ResolverError::InvalidResolvedFileLink(
                    ResolvedFileLinkError::SourceEqualsTarget,
                ));
            }
            Ok(BoundFileResource {
                resource_id,
                effect,
                source_path,
                target_path,
                store_root: store.root.clone(),
                source_components,
            })
        })
        .collect::<Result<Vec<_>, ResolverError>>()?;
    let mut task_store = |id: &StoreId, resource_id: &FullyQualifiedResourceId| {
        physical_stores
            .get(id)
            .map(|store| store.root.clone())
            .ok_or_else(|| ResolverError::MissingStore {
                resource_id: resource_id.clone(),
                store_id: id.clone(),
            })
    };
    let task_resources = match task_resolution {
        TaskResolution::Runtime => resolve_bound_tasks(context, tasks, task_store)?,
        TaskResolution::Migration => {
            for (id, instance, properties) in tasks {
                task::validate_migration_task(
                    &id,
                    &properties,
                    &instance,
                    context,
                    &mut task_store,
                )?;
            }
            Vec::new()
        }
    };
    let task_artifact_exclusions = physical_stores
        .values()
        .map(|store| store.root.as_path().clone())
        .chain(std::iter::once(context.state_directory.clone()))
        .chain(
            context
                .runtime_config_path
                .as_path()
                .parent()
                .and_then(|parent| ResolvedPath::new(parent).ok()),
        )
        .collect();
    Ok((
        root_profile,
        resources,
        task_resources,
        orchestration,
        checked_instances,
        task_artifact_exclusions,
    ))
}

struct FileDeclarationInput {
    resource_id: FullyQualifiedResourceId,
    effect: FileEffect,
    target_path: ResolvedPath,
    store_id: StoreId,
    source_components: SourceRelativePath,
}

type BoundTaskDeclaration = (
    FullyQualifiedResourceId,
    ResolvedInstance,
    crate::declaration::task::TaskProperties,
);

struct DeclarationInputs {
    root_profile: ProfileId,
    resources: Vec<FileDeclarationInput>,
    tasks: Vec<BoundTaskDeclaration>,
    orchestration: ResolvedOrchestration,
    checked_instances: Vec<String>,
    stores: BTreeMap<StoreId, PathBuf>,
    protected_paths: ProtectedPaths,
    declared_profiles: Vec<PathBuf>,
}

fn resolve_bound_tasks(
    context: &ResolverContext,
    tasks: Vec<BoundTaskDeclaration>,
    mut store: impl FnMut(
        &StoreId,
        &FullyQualifiedResourceId,
    ) -> Result<PhysicalStoreRoot, ResolverError>,
) -> Result<Vec<ResolvedTaskInput>, ResolverError> {
    tasks
        .into_iter()
        .map(|(id, instance, properties)| {
            task::resolve_task(id, &properties, &instance, context, &mut store)
        })
        .collect()
}

fn bind_declarations(
    context: &ResolverContext,
    environment: &EnvironmentConfig,
    selected_root_profile: Option<&str>,
    profiles: BTreeMap<ProfileId, DiscoveredProfile>,
    generation: ProfileGeneration,
    recovery: bool,
) -> Result<DeclarationInputs, ResolverError> {
    let root_profile = select_root_profile(environment, selected_root_profile, &profiles)?;
    let composed_profiles = compose_instances(&root_profile, &profiles)?;
    let checked_instances = composed_profiles
        .iter()
        .map(|instance| instance.name.to_string())
        .collect();
    let orchestration = resolve_orchestration(&composed_profiles, &profiles)?;
    let stores = bind_store_paths(context, environment)?;
    let profile_paths = profiles
        .values()
        .map(|profile| profile.file_path.clone())
        .collect::<Vec<_>>();
    let protected_paths = ProtectedPaths::bind(context, profile_paths, recovery)?;

    let mut resources = Vec::new();
    let mut tasks = Vec::new();
    for instance in composed_profiles {
        let profile = profiles
            .get(&instance.definition)
            .expect("composed profiles must have been discovered");
        for (raw_resource_id, resource) in profile.declaration.resources() {
            let resource_id = ResourceId::parse(raw_resource_id.to_owned()).map_err(|source| {
                ResolverError::InvalidIdentifier {
                    role: "resource ID",
                    value: raw_resource_id.to_owned(),
                    source,
                }
            })?;
            let resource_id = FullyQualifiedResourceId::in_instance(&instance.name, &resource_id);
            let properties = resource.properties();
            let kind = parse_kind(&resolve_string(
                properties.kind(),
                &instance,
                profile.declaration.id(),
                "kind",
            )?)
            .ok_or_else(|| ResolverError::InvalidPropertyValue {
                defining_profile: profile.declaration.id().to_owned(),
                instance: instance.name.to_string(),
                property: "kind",
                reason: "must be file or directory",
            })?;
            let operation = parse_operation(&resolve_string(
                properties.operation(),
                &instance,
                profile.declaration.id(),
                "operation",
            )?)
            .ok_or_else(|| ResolverError::InvalidPropertyValue {
                defining_profile: profile.declaration.id().to_owned(),
                instance: instance.name.to_string(),
                property: "operation",
                reason: "must be link or copy",
            })?;
            let effect = match (kind, operation) {
                (FileKind::File, FileOperation::Link) => FileEffect::Link,
                (FileKind::File, FileOperation::Copy) => FileEffect::Copy,
                (FileKind::Directory, FileOperation::Link) => FileEffect::DirectoryLink,
                (FileKind::Directory, FileOperation::Copy) if generation.version() >= 8 => {
                    FileEffect::DirectoryCopy
                }
                (FileKind::Directory, FileOperation::Copy) => {
                    return Err(ResolverError::InvalidPropertyValue {
                        defining_profile: profile.declaration.id().to_owned(),
                        instance: instance.name.to_string(),
                        property: "operation",
                        reason: "directory resources support only operation: link",
                    });
                }
            };
            let raw_store_id = properties.source().store();
            let store_id = StoreId::parse(raw_store_id.to_owned()).map_err(|source| {
                ResolverError::InvalidIdentifier {
                    role: "store ID",
                    value: raw_store_id.to_owned(),
                    source,
                }
            })?;
            if !stores.contains_key(&store_id) {
                return Err(ResolverError::MissingStore {
                    resource_id,
                    store_id,
                });
            }
            let source_components = parse_source_path(&resolve_string(
                properties.source().path(),
                &instance,
                profile.declaration.id(),
                "source.path",
            )?)?;
            let raw_target = resolve_string(
                properties.target(),
                &instance,
                profile.declaration.id(),
                "target",
            )?;
            let target_path = match effect {
                FileEffect::DirectoryCopy => {
                    directory_copy::bind_target(&raw_target, &protected_paths)?
                }
                _ => bind_target_path(&raw_target, context)?,
            };
            resources.push(FileDeclarationInput {
                resource_id,
                effect,
                target_path,
                store_id,
                source_components,
            });
        }
        for (raw_resource_id, resource) in profile.declaration.task_resources() {
            let local = ResourceId::parse(raw_resource_id.to_owned()).map_err(|source| {
                ResolverError::InvalidIdentifier {
                    role: "resource ID",
                    value: raw_resource_id.to_owned(),
                    source,
                }
            })?;
            let resource_id = FullyQualifiedResourceId::in_instance(&instance.name, &local);
            tasks.push((resource_id, instance.clone(), resource.properties().clone()));
        }
    }
    Ok(DeclarationInputs {
        root_profile,
        resources,
        tasks,
        orchestration,
        checked_instances,
        stores,
        protected_paths,
        declared_profiles: profiles
            .values()
            .map(|profile| profile.declared_path.clone())
            .collect(),
    })
}

#[derive(Clone, Debug)]
struct DiscoveredProfile {
    declared_path: PathBuf,
    declaration: ProfileDeclaration,
    file_path: ResolvedPath,
}

fn discover_profiles(
    context: &ResolverContext,
    environment: &EnvironmentConfig,
) -> Result<BTreeMap<ProfileId, DiscoveredProfile>, ResolverError> {
    discover_profiles_impl(context, environment, false)
}

fn discover_profiles_impl(
    context: &ResolverContext,
    environment: &EnvironmentConfig,
    allow_tasks: bool,
) -> Result<BTreeMap<ProfileId, DiscoveredProfile>, ResolverError> {
    discover_profiles_for_generation(
        context,
        environment,
        allow_tasks,
        ProfileGeneration::Current,
    )
}

fn discover_profiles_for_generation(
    context: &ResolverContext,
    environment: &EnvironmentConfig,
    allow_tasks: bool,
    generation: ProfileGeneration,
) -> Result<BTreeMap<ProfileId, DiscoveredProfile>, ResolverError> {
    #[cfg(test)]
    crate::test_support::assert_desired_dependencies_allowed();
    let config_directory = context
        .environment_config_path
        .as_ref()
        .parent()
        .ok_or(ResolverError::EnvironmentConfigHasNoParent)?;
    let mut candidates = BTreeMap::<ProfileId, Vec<DiscoveredProfile>>::new();

    for raw_path in environment.profile_discovery_paths() {
        let discovery_path = bind_configuration_path(raw_path, config_directory, context)?;
        let declared_metadata = fs::symlink_metadata(&discovery_path).map_err(|source| {
            ResolverError::ProfileDiscoveryIo {
                path: discovery_path.clone(),
                source,
            }
        })?;
        if is_link_or_reparse_point(&declared_metadata) {
            return Err(ResolverError::ProfileDiscoveryLinkOrReparsePoint {
                path: discovery_path,
            });
        }
        if !declared_metadata.is_dir() {
            return Err(ResolverError::ProfileDiscoveryNotDirectory {
                path: discovery_path,
            });
        }
        let physical_path = fs::canonicalize(&discovery_path).map_err(|source| {
            ResolverError::ProfileDiscoveryIo {
                path: discovery_path.clone(),
                source,
            }
        })?;

        let entries =
            fs::read_dir(&physical_path).map_err(|source| ResolverError::ProfileDiscoveryIo {
                path: physical_path.clone(),
                source,
            })?;
        for entry in entries {
            let entry = entry.map_err(|source| ResolverError::ProfileDiscoveryIo {
                path: physical_path.clone(),
                source,
            })?;
            let profile_path = entry.path();
            let metadata = fs::symlink_metadata(&profile_path).map_err(|source| {
                ResolverError::ProfileDiscoveryIo {
                    path: profile_path.clone(),
                    source,
                }
            })?;
            if is_link_or_reparse_point(&metadata) || !metadata.is_file() {
                continue;
            }
            if profile_path
                .extension()
                .and_then(|extension| extension.to_str())
                != Some("yaml")
            {
                continue;
            }
            let yaml =
                fs::read_to_string(&profile_path).map_err(|source| ResolverError::ReadProfile {
                    path: profile_path.clone(),
                    source,
                })?;
            let declaration = match generation {
                ProfileGeneration::Current => ProfileDeclaration::parse(&yaml),
                ProfileGeneration::SchemaEight => {
                    ProfileDeclaration::parse_generation(&yaml, generation)
                }
            }
            .map_err(|source| ResolverError::InvalidProfileSchema {
                path: profile_path.clone(),
                source,
            })?;
            if !allow_tasks && declaration.has_tasks() {
                return Err(ResolverError::TaskNotEnabled { path: profile_path });
            }
            let id = ProfileId::parse(declaration.id().to_owned()).map_err(|source| {
                ResolverError::InvalidIdentifier {
                    role: "profile ID",
                    value: declaration.id().to_owned(),
                    source,
                }
            })?;
            for parameter in declaration.parameters().keys() {
                ProfileId::parse(parameter.to_owned()).map_err(|source| {
                    ResolverError::InvalidIdentifier {
                        role: "parameter name",
                        value: parameter.clone(),
                        source,
                    }
                })?;
            }
            let declared_path = discovery_path.join(entry.file_name());
            let file_path = ResolvedPath::from_platform_canonicalized(profile_path)
                .map_err(ResolverError::InvalidPath)?;
            candidates.entry(id).or_default().push(DiscoveredProfile {
                declared_path,
                declaration,
                file_path,
            });
        }
    }

    if let Some((profile_id, profiles)) = candidates.iter().find(|(_, profiles)| profiles.len() > 1)
    {
        return Err(ResolverError::DuplicateProfileId {
            profile_id: profile_id.clone(),
            files: profiles
                .iter()
                .map(|profile| profile.file_path.clone())
                .collect(),
        });
    }

    Ok(candidates
        .into_iter()
        .map(|(profile_id, mut profiles)| {
            (
                profile_id,
                profiles
                    .pop()
                    .expect("each discovered profile ID must have one declaration"),
            )
        })
        .collect())
}

fn select_root_profile(
    environment: &EnvironmentConfig,
    selected_root_profile: Option<&str>,
    profiles: &BTreeMap<ProfileId, DiscoveredProfile>,
) -> Result<ProfileId, ResolverError> {
    let raw_root_profile = match selected_root_profile {
        Some(profile_id) => profile_id,
        None => environment
            .default_profile()
            .ok_or(ResolverError::MissingRootProfile)?,
    };
    let root_profile = ProfileId::parse(raw_root_profile.to_owned()).map_err(|source| {
        ResolverError::InvalidIdentifier {
            role: "root profile ID",
            value: raw_root_profile.to_owned(),
            source,
        }
    })?;
    if !profiles.contains_key(&root_profile) {
        return Err(ResolverError::RootProfileNotDiscovered { root_profile });
    }

    Ok(root_profile)
}

#[derive(Clone, Debug)]
struct ResolvedInstance {
    definition: ProfileId,
    name: InstanceNamespace,
    bindings: BTreeMap<String, ParameterValue>,
}

fn literal_string(
    value: &ValueOrReference,
    defining_profile: &str,
    instance: &str,
    property: &'static str,
) -> Result<String, ResolverError> {
    match value {
        ValueOrReference::Value(value) => {
            value.as_string().map(ToOwned::to_owned).ok_or_else(|| {
                ResolverError::InvalidPropertyValue {
                    defining_profile: defining_profile.to_owned(),
                    instance: instance.to_owned(),
                    property,
                    reason: "must be a string",
                }
            })
        }
        ValueOrReference::Reference(_) => Err(ResolverError::InvalidPropertyValue {
            defining_profile: defining_profile.to_owned(),
            instance: instance.to_owned(),
            property,
            reason: "reference has no instance scope",
        }),
    }
}

fn resolve_string(
    value: &ValueOrReference,
    instance: &ResolvedInstance,
    defining_profile: &str,
    property: &'static str,
) -> Result<String, ResolverError> {
    match value {
        ValueOrReference::Value(value) => {
            value.as_string().map(ToOwned::to_owned).ok_or_else(|| {
                ResolverError::InvalidPropertyValue {
                    defining_profile: defining_profile.to_owned(),
                    instance: instance.name.to_string(),
                    property,
                    reason: "must be a string",
                }
            })
        }
        ValueOrReference::Reference(name) => {
            resolve_string_parameter(name, instance, defining_profile, property)
                .map(ToOwned::to_owned)
        }
    }
}

fn resolve_string_parameter<'a>(
    name: &str,
    instance: &'a ResolvedInstance,
    defining_profile: &str,
    property: &'static str,
) -> Result<&'a str, ResolverError> {
    instance
        .bindings
        .get(name)
        .ok_or_else(|| ResolverError::UndeclaredParameterReference {
            defining_profile: defining_profile.to_owned(),
            instance: instance.name.to_string(),
            property,
            parameter: name.to_owned(),
        })?
        .as_string()
        .ok_or_else(|| ResolverError::InvalidPropertyValue {
            defining_profile: defining_profile.to_owned(),
            instance: instance.name.to_string(),
            property,
            reason: "resolved parameter must be a string",
        })
}

fn compose_instances(
    root: &ProfileId,
    profiles: &BTreeMap<ProfileId, DiscoveredProfile>,
) -> Result<Vec<ResolvedInstance>, ResolverError> {
    if !profiles[root].declaration.parameters().is_empty() {
        return Err(ResolverError::ParameterizedRoot {
            root_profile: root.clone(),
        });
    }
    fn visit(
        definition: &ProfileId,
        name: InstanceNamespace,
        bindings: BTreeMap<String, ParameterValue>,
        profiles: &BTreeMap<ProfileId, DiscoveredProfile>,
        visiting: &mut Vec<ProfileId>,
        instances: &mut BTreeMap<InstanceNamespace, ResolvedInstance>,
    ) -> Result<(), ResolverError> {
        if let Some(start) = visiting.iter().position(|current| current == definition) {
            let mut cycle = visiting[start..].to_vec();
            cycle.push(definition.clone());
            return Err(ResolverError::IncludeCycle { cycle });
        }
        if let Some(existing) = instances.get(&name) {
            if existing.definition == *definition && existing.bindings == bindings {
                return Ok(());
            }
            return Err(ResolverError::ConflictingInstance { instance: name });
        }
        instances.insert(
            name.clone(),
            ResolvedInstance {
                definition: definition.clone(),
                name: name.clone(),
                bindings: bindings.clone(),
            },
        );
        visiting.push(definition.clone());
        let profile = &profiles[definition].declaration;
        for include in profile.includes() {
            let child_definition = ProfileId::parse(include.id().to_owned()).map_err(|source| {
                ResolverError::InvalidIdentifier {
                    role: "included profile ID",
                    value: include.id().to_owned(),
                    source,
                }
            })?;
            let child = profiles.get(&child_definition).ok_or_else(|| {
                ResolverError::MissingIncludedProfile {
                    including_profile: definition.clone(),
                    included_profile: child_definition.clone(),
                }
            })?;
            let child_alias = match include.as_name() {
                Some(value) => ProfileId::parse(value.to_owned()).map_err(|source| {
                    ResolverError::InvalidIdentifier {
                        role: "instance ID",
                        value: value.to_owned(),
                        source,
                    }
                })?,
                None => child_definition.clone(),
            };
            let child_name = name.child(&child_alias);
            let mut child_bindings = BTreeMap::new();
            for (parameter, parameter_type) in child.declaration.parameters() {
                let value = include.bindings().get(parameter).ok_or_else(|| {
                    ResolverError::MissingParameterBinding {
                        defining_profile: child.declaration.id().to_owned(),
                        instance: child_name.to_string(),
                        parameter: parameter.clone(),
                    }
                })?;
                let value = match value {
                    ValueOrReference::Value(value) => value.clone(),
                    ValueOrReference::Reference(reference) => bindings
                        .get(reference)
                        .cloned()
                        .ok_or_else(|| ResolverError::UndeclaredParameterReference {
                            defining_profile: definition.to_string(),
                            instance: name.to_string(),
                            property: "include binding",
                            parameter: reference.clone(),
                        })?,
                };
                if !value.matches(*parameter_type) {
                    return Err(ResolverError::InvalidParameterBinding {
                        defining_profile: child.declaration.id().to_owned(),
                        instance: child_name.to_string(),
                        parameter: parameter.clone(),
                        reason: "does not match declared type",
                    });
                }
                child_bindings.insert(parameter.clone(), value);
            }
            if let Some(unknown) = include
                .bindings()
                .keys()
                .find(|key| !child.declaration.parameters().contains_key(*key))
            {
                return Err(ResolverError::UnknownParameterBinding {
                    defining_profile: child.declaration.id().to_owned(),
                    instance: child_name.to_string(),
                    parameter: unknown.clone(),
                });
            }
            visit(
                &child_definition,
                child_name,
                child_bindings,
                profiles,
                visiting,
                instances,
            )?;
        }
        visiting.pop();
        Ok(())
    }
    let mut instances = BTreeMap::new();
    visit(
        root,
        InstanceNamespace::root(root),
        BTreeMap::new(),
        profiles,
        &mut Vec::new(),
        &mut instances,
    )?;
    Ok(instances.into_values().collect())
}

/// Resolves declaration-local ordering syntax to stable, instance-qualified facts.
///
/// This operates only on parsed declarations and composed instance identities, before
/// source verification or any managed-target inspection boundary.
fn resolve_orchestration(
    instances: &[ResolvedInstance],
    profiles: &BTreeMap<ProfileId, DiscoveredProfile>,
) -> Result<ResolvedOrchestration, ResolverError> {
    let root = &instances[0].name;
    let root_id = root.to_string();
    let root_profile = &profiles[&instances[0].definition].declaration;
    let by_name = instances
        .iter()
        .map(|i| (i.name.to_string(), i))
        .collect::<BTreeMap<_, _>>();
    let phase_id = |name: &str| format!("stage/{root_id}/{name}");
    let phase_names = root_profile
        .stages()
        .map(|(name, _)| name.to_owned())
        .collect::<BTreeSet<_>>();
    for name in &phase_names {
        valid_orchestration_name(name, "stage")?;
    }
    let mut stages = Vec::new();
    for (name, declaration) in root_profile.stages() {
        let mut after = BTreeSet::new();
        for predecessor in declaration.after() {
            valid_orchestration_name(predecessor, "stage after")?;
            if !phase_names.contains(predecessor) {
                return Err(ResolverError::InvalidOrchestrationReference {
                    reference: predecessor.clone(),
                    relation: "stage after",
                    reason: "does not name a root phase",
                });
            }
            if predecessor == name || !after.insert(predecessor.clone()) {
                return Err(ResolverError::InvalidOrchestrationRelation {
                    owner: phase_id(name),
                    reference: phase_id(predecessor),
                    relation: "stage after",
                    reason: if predecessor == name {
                        "must not reference itself"
                    } else {
                        "must not contain duplicates"
                    },
                });
            }
        }
        stages.push(ResolvedStage::new(
            phase_id(name),
            after.into_iter().map(|n| phase_id(&n)).collect(),
        ));
    }
    reject_stage_cycle(&stages)?;
    let mut memberships = BTreeMap::new();
    walk_memberships(
        &root_id,
        &root_id,
        None,
        &by_name,
        profiles,
        &phase_names,
        &mut memberships,
    )?;
    let resource_ids = instances
        .iter()
        .flat_map(|instance| {
            profiles[&instance.definition]
                .declaration
                .all_resource_orchestration()
                .map(move |(local, _, _)| format!("{}/{local}", instance.name))
        })
        .collect::<BTreeSet<_>>();
    let mut edges: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    let mut canonical_edges = BTreeSet::new();
    for instance in instances {
        let declaration = &profiles[&instance.definition].declaration;
        let owner = instance.name.to_string();
        for (local, _, depends_on) in declaration.all_resource_orchestration() {
            let after = format!("{owner}/{local}");
            for reference in depends_on {
                valid_orchestration_name(reference, "depends_on")?;
                let before = format!("{owner}/{reference}");
                insert_dependency(
                    &before,
                    &after,
                    &format!(
                        "profile={}; include_path={}; resource={local}; field=depends_on",
                        instance.definition, owner
                    ),
                    &resource_ids,
                    &mut canonical_edges,
                    &mut edges,
                )?;
            }
        }
        for dependency in declaration.resource_dependencies() {
            let before = resolve_parent_endpoint(
                dependency.before(),
                instance,
                &by_name,
                profiles,
                &resource_ids,
            )?;
            let after = resolve_parent_endpoint(
                dependency.after(),
                instance,
                &by_name,
                profiles,
                &resource_ids,
            )?;
            if before.rsplit_once('/').unwrap().0 == after.rsplit_once('/').unwrap().0 {
                return Err(ResolverError::InvalidOrchestrationRelation {
                    owner,
                    reference: format!("{before} -> {after}"),
                    relation: "resource_dependencies",
                    reason: "endpoints must be in different instances",
                });
            }
            let source = format!(
                "profile={}; include_path={}; resource={} -> {}; field=resource_dependencies",
                instance.definition,
                instance.name,
                dependency.before(),
                dependency.after()
            );
            insert_dependency(
                &before,
                &after,
                &source,
                &resource_ids,
                &mut canonical_edges,
                &mut edges,
            )?;
        }
    }
    let mut resources = Vec::new();
    for resource in resource_ids {
        let (phase, source) = memberships
            .remove(&resource)
            .expect("every resource is visited");
        let dependencies = edges.remove(&resource).unwrap_or_default();
        let ids = dependencies
            .keys()
            .map(|id| FullyQualifiedResourceId::parse(id).expect("canonical resource"))
            .collect();
        let sources = dependencies
            .into_iter()
            .map(|(id, source)| {
                (
                    FullyQualifiedResourceId::parse(&id).expect("canonical resource"),
                    source,
                )
            })
            .collect();
        resources.push(
            ResolvedResourceOrchestration::new(
                FullyQualifiedResourceId::parse(&resource).expect("canonical resource"),
                phase.map(|name| phase_id(&name)),
                ids,
            )
            .with_provenance(source, sources),
        );
    }
    Ok(ResolvedOrchestration::new(stages, resources))
}

fn valid_orchestration_name(value: &str, relation: &'static str) -> Result<(), ResolverError> {
    ResourceId::parse(value.to_owned())
        .map(|_| ())
        .map_err(|_| ResolverError::InvalidOrchestrationReference {
            reference: value.to_owned(),
            relation,
            reason: "must be a local identifier",
        })
}

fn reject_stage_cycle(stages: &[ResolvedStage]) -> Result<(), ResolverError> {
    fn visit<'a>(
        id: &'a str,
        lookup: &BTreeMap<&'a str, &'a ResolvedStage>,
        active: &mut BTreeSet<&'a str>,
        done: &mut BTreeSet<&'a str>,
    ) -> Result<(), ResolverError> {
        if done.contains(id) {
            return Ok(());
        }
        if !active.insert(id) {
            return Err(ResolverError::InvalidOrchestrationRelation {
                owner: id.to_owned(),
                reference: id.to_owned(),
                relation: "stage after",
                reason: "contains a cycle",
            });
        }
        for predecessor in lookup[id].after() {
            visit(predecessor, lookup, active, done)?;
        }
        active.remove(id);
        done.insert(id);
        Ok(())
    }
    let lookup = stages
        .iter()
        .map(|s| (s.id(), s))
        .collect::<BTreeMap<_, _>>();
    let mut done = BTreeSet::new();
    for stage in stages {
        visit(stage.id(), &lookup, &mut BTreeSet::new(), &mut done)?;
    }
    Ok(())
}

type Memberships = BTreeMap<String, (Option<String>, Option<String>)>;

fn membership_source_rank(source: &str) -> (u8, &str, &str) {
    let include = source.contains("field=includes.stage");
    let path = source
        .split("include_path=")
        .nth(1)
        .and_then(|suffix| suffix.split(';').next())
        .unwrap_or("");
    (u8::from(!include), path, source)
}

fn walk_memberships(
    root: &str,
    current: &str,
    inherited: Option<(String, String)>,
    instances: &BTreeMap<String, &ResolvedInstance>,
    profiles: &BTreeMap<ProfileId, DiscoveredProfile>,
    phases: &BTreeSet<String>,
    output: &mut Memberships,
) -> Result<(), ResolverError> {
    let instance = instances[current];
    let declaration = &profiles[&instance.definition].declaration;
    if current != root && declaration.declares_stages() {
        return Err(ResolverError::InvalidOrchestrationRelation {
            owner: current.to_owned(),
            reference: "stages".to_owned(),
            relation: "root phases",
            reason: "included profiles must not declare stages",
        });
    }
    for (local, stage, _) in declaration.all_resource_orchestration() {
        valid_orchestration_name(local, "resource ID")?;
        if let Some(name) = stage {
            valid_orchestration_name(name, "resource stage")?;
        }
        let effective = inherited
            .as_ref()
            .map(|(name, _)| name.clone())
            .or_else(|| stage.map(ToOwned::to_owned));
        if let Some(name) = &effective
            && !phases.contains(name)
        {
            return Err(ResolverError::InvalidOrchestrationReference {
                reference: name.clone(),
                relation: "resource stage",
                reason: "does not name a root phase",
            });
        }
        let source = inherited
            .as_ref()
            .map(|(_, source)| format!("{source}; resource={local}"))
            .or_else(|| {
                stage.map(|_| {
                    format!(
                        "profile={}; include_path={current}; resource={local}; field=stage",
                        instance.definition
                    )
                })
            });
        let id = format!("{current}/{local}");
        match output.entry(id.clone()) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert((effective, source));
            }
            std::collections::btree_map::Entry::Occupied(mut entry) => {
                if entry.get().0 != effective {
                    return Err(ResolverError::InvalidOrchestrationRelation {
                        owner: id,
                        reference: format!("{:?} versus {:?}", entry.get().0, effective),
                        relation: "effective stage",
                        reason: "repeated instance has conflicting memberships",
                    });
                }
                if let Some(candidate) = source {
                    let incumbent = &entry.get().1;
                    if incumbent.as_ref().is_none_or(|s| {
                        membership_source_rank(&candidate) < membership_source_rank(s)
                    }) {
                        entry.get_mut().1 = Some(candidate);
                    }
                }
            }
        }
    }
    for include in declaration.includes() {
        if let Some(name) = include.stage() {
            valid_orchestration_name(name, "include stage")?;
        }
        let alias = include.as_name().unwrap_or(include.id());
        let child = format!("{current}/{alias}");
        if !instances.contains_key(&child) {
            return Err(ResolverError::InvalidOrchestrationReference {
                reference: child,
                relation: "include",
                reason: "does not name a resolved instance",
            });
        }
        let next = inherited.clone().or_else(|| {
            include.stage().map(|name| {
                (
                    name.to_owned(),
                    format!(
                        "profile={}; include_path={child}; field=includes.stage",
                        instance.definition
                    ),
                )
            })
        });
        walk_memberships(root, &child, next, instances, profiles, phases, output)?;
    }
    Ok(())
}

fn resolve_parent_endpoint(
    reference: &str,
    declaring: &ResolvedInstance,
    instances: &BTreeMap<String, &ResolvedInstance>,
    profiles: &BTreeMap<ProfileId, DiscoveredProfile>,
    resources: &BTreeSet<String>,
) -> Result<String, ResolverError> {
    let parts = reference.split('/').collect::<Vec<_>>();
    if parts.is_empty()
        || parts
            .iter()
            .any(|part| valid_orchestration_name(part, "resource_dependencies").is_err())
    {
        return Err(ResolverError::InvalidOrchestrationReference {
            reference: reference.to_owned(),
            relation: "resource_dependencies",
            reason: "must be a local resource or include-alias path",
        });
    }
    if parts.len() > 1 && parts[0] == instances.keys().next().expect("root instance") {
        return Err(ResolverError::InvalidOrchestrationReference {
            reference: reference.to_owned(),
            relation: "resource_dependencies",
            reason: "must not contain the selected root prefix",
        });
    }
    let mut current = declaring.name.to_string();
    for alias in &parts[..parts.len() - 1] {
        let profile = &profiles[&instances[&current].definition].declaration;
        let count = profile
            .includes()
            .iter()
            .filter(|include| include.as_name().unwrap_or(include.id()) == *alias)
            .count();
        if count != 1 {
            return Err(ResolverError::InvalidOrchestrationReference {
                reference: reference.to_owned(),
                relation: "resource_dependencies",
                reason: if count == 0 {
                    "does not follow an include edge"
                } else {
                    "has an ambiguous include alias"
                },
            });
        }
        current = format!("{current}/{alias}");
    }
    let id = format!("{current}/{}", parts[parts.len() - 1]);
    if !resources.contains(&id) {
        return Err(ResolverError::InvalidOrchestrationReference {
            reference: reference.to_owned(),
            relation: "resource_dependencies",
            reason: "does not name a resource in the declaring closure",
        });
    }
    Ok(id)
}

fn insert_dependency(
    before: &str,
    after: &str,
    source: &str,
    resources: &BTreeSet<String>,
    seen: &mut BTreeSet<(String, String)>,
    edges: &mut BTreeMap<String, BTreeMap<String, String>>,
) -> Result<(), ResolverError> {
    if !resources.contains(before) || !resources.contains(after) {
        return Err(ResolverError::InvalidOrchestrationReference {
            reference: if !resources.contains(before) {
                before
            } else {
                after
            }
            .to_owned(),
            relation: "dependency",
            reason: "does not name a resolved resource instance",
        });
    }
    if before == after || !seen.insert((before.to_owned(), after.to_owned())) {
        return Err(ResolverError::InvalidOrchestrationRelation {
            owner: after.to_owned(),
            reference: before.to_owned(),
            relation: "dependency",
            reason: if before == after {
                "must not reference itself"
            } else {
                "must not contain duplicate canonical edges"
            },
        });
    }
    edges
        .entry(after.to_owned())
        .or_default()
        .insert(before.to_owned(), source.to_owned());
    Ok(())
}

fn compose_profiles(
    root_profile: &ProfileId,
    profiles: &BTreeMap<ProfileId, DiscoveredProfile>,
) -> Result<Vec<ProfileId>, ResolverError> {
    fn visit(
        profile_id: &ProfileId,
        profiles: &BTreeMap<ProfileId, DiscoveredProfile>,
        visiting: &mut Vec<ProfileId>,
        visited: &mut BTreeSet<ProfileId>,
        output: &mut Vec<ProfileId>,
    ) -> Result<(), ResolverError> {
        if visited.contains(profile_id) {
            return Ok(());
        }
        if let Some(cycle_start) = visiting.iter().position(|current| current == profile_id) {
            let mut cycle = visiting[cycle_start..].to_vec();
            cycle.push(profile_id.clone());
            return Err(ResolverError::IncludeCycle { cycle });
        }

        let profile = profiles
            .get(profile_id)
            .expect("included profiles must be checked before traversal");
        visiting.push(profile_id.clone());
        for include in profile.declaration.includes() {
            let included_profile = ProfileId::parse(include.id().to_owned()).map_err(|source| {
                ResolverError::InvalidIdentifier {
                    role: "included profile ID",
                    value: include.id().to_owned(),
                    source,
                }
            })?;
            if !profiles.contains_key(&included_profile) {
                return Err(ResolverError::MissingIncludedProfile {
                    including_profile: profile_id.clone(),
                    included_profile,
                });
            }
            visit(&included_profile, profiles, visiting, visited, output)?;
        }
        visiting.pop();
        visited.insert(profile_id.clone());
        output.push(profile_id.clone());
        Ok(())
    }

    let mut visiting = Vec::new();
    let mut visited = BTreeSet::new();
    let mut output = Vec::new();
    visit(
        root_profile,
        profiles,
        &mut visiting,
        &mut visited,
        &mut output,
    )?;
    Ok(output)
}

#[derive(Debug)]
struct ResolvedStore {
    root: PhysicalStoreRoot,
}

fn resolve_stores(
    context: &ResolverContext,
    environment: &EnvironmentConfig,
) -> Result<BTreeMap<StoreId, ResolvedStore>, ResolverError> {
    bind_store_paths(context, environment)?
        .into_iter()
        .map(|(id, path)| {
            let store = verify_bound_store(&id, &path)?;
            Ok((id, store))
        })
        .collect()
}

fn verify_bound_store(id: &StoreId, path: &Path) -> Result<ResolvedStore, ResolverError> {
    let root = resolve_store_root(path).map_err(|source| ResolverError::StoreVerification {
        store_id: id.clone(),
        source,
    })?;
    Ok(ResolvedStore { root })
}

fn bind_store_paths(
    context: &ResolverContext,
    environment: &EnvironmentConfig,
) -> Result<BTreeMap<StoreId, PathBuf>, ResolverError> {
    let config_directory = context
        .environment_config_path
        .as_ref()
        .parent()
        .ok_or(ResolverError::EnvironmentConfigHasNoParent)?;
    let mut stores = BTreeMap::new();

    for (raw_store_id, store) in environment.stores() {
        let store_id = StoreId::parse(raw_store_id.to_owned()).map_err(|source| {
            ResolverError::InvalidIdentifier {
                role: "store ID",
                value: raw_store_id.to_owned(),
                source,
            }
        })?;
        let declared_root = bind_configuration_path(store.path(), config_directory, context)?;
        stores.insert(store_id, declared_root);
    }

    Ok(stores)
}

fn bind_configuration_path(
    raw_path: &str,
    relative_base: &Path,
    context: &ResolverContext,
) -> Result<PathBuf, ResolverError> {
    if raw_path == "~"
        || (raw_path.starts_with('~') && !raw_path.starts_with("~/"))
        || (has_windows_drive_prefix(raw_path) && !Path::new(raw_path).is_absolute())
    {
        return Err(ResolverError::InvalidConfigurationPath {
            value: raw_path.to_owned(),
        });
    }
    if let Some(relative_to_home) = raw_path.strip_prefix("~/") {
        return Ok(context.home_directory.as_ref().join(relative_to_home));
    }

    let path = Path::new(raw_path);
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        Ok(relative_base.join(path))
    }
}

fn parse_source_path(raw_path: &str) -> Result<SourceRelativePath, ResolverError> {
    SourceRelativePath::parse(raw_path).map_err(|_| ResolverError::InvalidSourcePath {
        value: raw_path.to_owned(),
    })
}

/// Binds syntactically valid source components beneath a verified store root without inspecting the final source entry.
fn bind_source_path(
    store_root: &PhysicalStoreRoot,
    source_path: &SourceRelativePath,
) -> Result<ResolvedPath, ResolverError> {
    let mut path = store_root.as_path().as_ref().to_path_buf();
    for component in source_path.components() {
        path.push(component);
    }
    ResolvedPath::new(path).map_err(ResolverError::InvalidPath)
}

fn bind_target_path(
    raw_target: &str,
    context: &ResolverContext,
) -> Result<ResolvedPath, ResolverError> {
    bind_target_below(raw_target, &context.home_directory)
}

fn bind_target_below(raw_target: &str, home: &ResolvedPath) -> Result<ResolvedPath, ResolverError> {
    let raw_path = if let Some(relative_to_home) = raw_target.strip_prefix("~/") {
        home.as_ref().join(relative_to_home)
    } else {
        let path = Path::new(raw_target);
        if !path.is_absolute() {
            return Err(ResolverError::InvalidTargetPath {
                value: raw_target.to_owned(),
            });
        }
        path.to_path_buf()
    };
    if raw_target
        .strip_prefix("~/")
        .unwrap_or(raw_target)
        .split('/')
        .any(|component| component == "." || component == "..")
        || raw_path.components().any(|component| {
            matches!(
                component,
                std::path::Component::CurDir | std::path::Component::ParentDir
            )
        })
    {
        return Err(ResolverError::InvalidTargetPath {
            value: raw_target.to_owned(),
        });
    }

    let target_path = ResolvedPath::new(raw_path).map_err(ResolverError::InvalidPath)?;
    if !target_path.as_ref().starts_with(home.as_ref()) {
        return Err(ResolverError::TargetOutsideHome { target_path });
    }
    Ok(target_path)
}

struct ProtectedPaths {
    declared_home: ResolvedPath,
    canonical_home: ResolvedPath,
    home_bound: bool,
    runtime_config_path: ResolvedPath,
    environment_config_path: ResolvedPath,
    runtime_config_directory: ResolvedPath,
    state_directory: ResolvedPath,
    profile_paths: Vec<ResolvedPath>,
}

impl ProtectedPaths {
    fn new(
        context: &ResolverContext,
        profile_paths: Vec<ResolvedPath>,
    ) -> Result<Self, ResolverError> {
        Self::bind(context, profile_paths, false)
    }

    fn bind(
        context: &ResolverContext,
        profile_paths: Vec<ResolvedPath>,
        recovery: bool,
    ) -> Result<Self, ResolverError> {
        let (canonical_home, home_bound) = match canonical_home_directory(&context.home_directory) {
            Ok(home) => (home, true),
            Err(_) if recovery => (context.home_directory.clone(), false),
            Err(error) => return Err(error),
        };
        let runtime_config_path = resolve_home_alias(
            &context.home_directory,
            &canonical_home,
            &context.runtime_config_path,
        )?;
        let environment_config_path = resolve_home_alias(
            &context.home_directory,
            &canonical_home,
            &context.environment_config_path,
        )?;
        let state_directory = resolve_home_alias(
            &context.home_directory,
            &canonical_home,
            &context.state_directory,
        )?;
        let profile_paths = profile_paths
            .into_iter()
            .map(|path| resolve_home_alias(&context.home_directory, &canonical_home, &path))
            .collect::<Result<Vec<_>, _>>()?;
        let runtime_config_directory = runtime_config_path
            .as_ref()
            .parent()
            .ok_or(ResolverError::RuntimeConfigHasNoParent)?;
        let runtime_config_directory = ResolvedPath::new(runtime_config_directory.to_path_buf())
            .map_err(ResolverError::InvalidPath)?;
        Ok(Self {
            declared_home: context.home_directory.clone(),
            canonical_home,
            home_bound,
            runtime_config_path,
            environment_config_path,
            runtime_config_directory,
            state_directory,
            profile_paths,
        })
    }

    fn ensure_target_allowed(
        &self,
        target_path: &ResolvedPath,
        stores: &BTreeMap<StoreId, ResolvedStore>,
    ) -> Result<(), ResolverError> {
        let physical_target_path =
            resolve_home_alias(&self.declared_home, &self.canonical_home, target_path)?;
        let protected = [
            (&self.runtime_config_path, "runtime configuration file"),
            (
                &self.environment_config_path,
                "environment configuration file",
            ),
        ];
        if let Some((_, protected_by)) = protected
            .iter()
            .find(|(path, _)| *path == &physical_target_path)
        {
            return Err(ResolverError::ProtectedTarget {
                target_path: target_path.clone(),
                protected_by,
            });
        }
        if physical_target_path
            .as_ref()
            .starts_with(self.runtime_config_directory.as_ref())
        {
            return Err(ResolverError::ProtectedTarget {
                target_path: target_path.clone(),
                protected_by: "runtime configuration directory",
            });
        }
        if physical_target_path
            .as_ref()
            .starts_with(self.state_directory.as_ref())
        {
            return Err(ResolverError::ProtectedTarget {
                target_path: target_path.clone(),
                protected_by: "state directory",
            });
        }
        if self
            .profile_paths
            .iter()
            .any(|path| path == &physical_target_path)
        {
            return Err(ResolverError::ProtectedTarget {
                target_path: target_path.clone(),
                protected_by: "profile file",
            });
        }
        if stores.values().any(|store| {
            physical_target_path
                .as_ref()
                .starts_with(store.root.as_path().as_ref())
        }) {
            return Err(ResolverError::ProtectedTarget {
                target_path: target_path.clone(),
                protected_by: "local store root",
            });
        }

        Ok(())
    }
}

pub(crate) fn canonical_home_directory(
    home_directory: &ResolvedPath,
) -> Result<ResolvedPath, ResolverError> {
    let canonical_home = fs::canonicalize(home_directory.as_ref()).map_err(|source| {
        ResolverError::HomeDirectoryIo {
            path: home_directory.as_ref().to_path_buf(),
            source,
        }
    })?;
    let metadata =
        fs::metadata(&canonical_home).map_err(|source| ResolverError::HomeDirectoryIo {
            path: canonical_home.clone(),
            source,
        })?;
    if !metadata.is_dir() {
        return Err(ResolverError::HomeDirectoryNotDirectory {
            path: canonical_home,
        });
    }

    ResolvedPath::from_platform_canonicalized(canonical_home).map_err(ResolverError::InvalidPath)
}

pub(crate) fn resolve_home_alias(
    declared_home: &ResolvedPath,
    canonical_home: &ResolvedPath,
    path: &ResolvedPath,
) -> Result<ResolvedPath, ResolverError> {
    if path.as_ref().starts_with(canonical_home.as_ref()) {
        return Ok(path.clone());
    }
    let Ok(relative_path) = path.as_ref().strip_prefix(declared_home.as_ref()) else {
        return Ok(path.clone());
    };

    ResolvedPath::new(canonical_home.as_ref().join(relative_path))
        .map_err(ResolverError::InvalidPath)
}

/// The reason declarations cannot be resolved to safe canonical Desired input.
#[derive(Debug)]
pub(crate) enum ResolverError {
    EnvironmentConfigHasNoParent,
    RuntimeConfigHasNoParent,
    HomeDirectoryIo {
        path: PathBuf,
        source: io::Error,
    },
    HomeDirectoryNotDirectory {
        path: PathBuf,
    },
    InvalidPath(ResolvedPathError),
    InvalidConfigurationPath {
        value: String,
    },
    ProfileDiscoveryIo {
        path: PathBuf,
        source: io::Error,
    },
    ProfileDiscoveryNotDirectory {
        path: PathBuf,
    },
    ProfileDiscoveryLinkOrReparsePoint {
        path: PathBuf,
    },
    ReadProfile {
        path: PathBuf,
        source: io::Error,
    },
    InvalidProfileSchema {
        path: PathBuf,
        source: ProfileParseError,
    },
    TaskNotEnabled {
        path: PathBuf,
    },
    InvalidTask {
        resource_id: FullyQualifiedResourceId,
        reason: String,
    },
    InvalidIdentifier {
        role: &'static str,
        value: String,
        source: IdentifierError,
    },
    DuplicateProfileId {
        profile_id: ProfileId,
        files: Vec<ResolvedPath>,
    },
    MissingRootProfile,
    RootProfileNotDiscovered {
        root_profile: ProfileId,
    },
    ParameterizedRoot {
        root_profile: ProfileId,
    },
    InvalidMigrationCandidate {
        root: ProfileId,
        reason: String,
    },
    UncoveredMigrationProfiles {
        profiles: Vec<ProfileId>,
    },
    ConflictingInstance {
        instance: InstanceNamespace,
    },
    MissingParameterBinding {
        defining_profile: String,
        instance: String,
        parameter: String,
    },
    UnknownParameterBinding {
        defining_profile: String,
        instance: String,
        parameter: String,
    },
    InvalidParameterBinding {
        defining_profile: String,
        instance: String,
        parameter: String,
        reason: &'static str,
    },
    UndeclaredParameterReference {
        defining_profile: String,
        instance: String,
        property: &'static str,
        parameter: String,
    },
    InvalidPropertyValue {
        defining_profile: String,
        instance: String,
        property: &'static str,
        reason: &'static str,
    },
    InvalidOrchestrationReference {
        reference: String,
        relation: &'static str,
        reason: &'static str,
    },
    InvalidOrchestrationRelation {
        owner: String,
        reference: String,
        relation: &'static str,
        reason: &'static str,
    },
    MissingIncludedProfile {
        including_profile: ProfileId,
        included_profile: ProfileId,
    },
    IncludeCycle {
        cycle: Vec<ProfileId>,
    },
    StoreVerification {
        store_id: StoreId,
        source: SourceVerificationError,
    },
    MissingStore {
        resource_id: FullyQualifiedResourceId,
        store_id: StoreId,
    },
    InvalidSourcePath {
        value: String,
    },
    SourceVerification {
        resource_id: FullyQualifiedResourceId,
        source: SourceVerificationError,
    },
    InvalidDirectoryCopyDefinition(crate::domain::hashes::CanonicalHashError),
    DirectoryCopySource {
        path: ResolvedPath,
        source: Box<crate::inspection::directory_copy::TreeObservation>,
    },
    InvalidTargetPath {
        value: String,
    },
    TargetOutsideHome {
        target_path: ResolvedPath,
    },
    ProtectedTarget {
        target_path: ResolvedPath,
        protected_by: &'static str,
    },
    TargetOverlapsProtectedPath {
        target_path: ResolvedPath,
        protected_path: ResolvedPath,
    },
    UnsupportedFileOperation {
        resource_id: FullyQualifiedResourceId,
        operation: &'static str,
    },
    InvalidResolvedFileLink(ResolvedFileLinkError),
    InvalidResolvedDirectoryLink(crate::domain::directory_link::ResolvedDirectoryLinkError),
    DirectoryLinkApplyNotImplemented {
        resource_id: FullyQualifiedResourceId,
    },
    InvalidResolvedFileCopy(crate::domain::file_copy::ResolvedFileCopyError),
    ReadCopySource {
        path: ResolvedPath,
        source: io::Error,
    },
    InvalidContentFingerprint(crate::domain::file_copy::ContentFingerprintError),
    InvalidDesired(ResolvedDesiredError),
}

impl fmt::Display for ResolverError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EnvironmentConfigHasNoParent => {
                formatter.write_str("environment configuration path has no parent directory")
            }
            Self::RuntimeConfigHasNoParent => {
                formatter.write_str("runtime configuration path has no parent directory")
            }
            Self::HomeDirectoryIo { path, source } => {
                write!(
                    formatter,
                    "cannot access home directory {}: {source}",
                    path.display()
                )
            }
            Self::HomeDirectoryNotDirectory { path } => {
                write!(
                    formatter,
                    "home directory is not a directory: {}",
                    path.display()
                )
            }
            Self::InvalidPath(error) => error.fmt(formatter),
            Self::InvalidConfigurationPath { value } => {
                write!(formatter, "invalid configuration-level path: {value}")
            }
            Self::ProfileDiscoveryIo { path, source } => {
                write!(
                    formatter,
                    "cannot inspect profile discovery path {}: {source}",
                    path.display()
                )
            }
            Self::ProfileDiscoveryNotDirectory { path } => {
                write!(
                    formatter,
                    "profile discovery path is not a directory: {}",
                    path.display()
                )
            }
            Self::ProfileDiscoveryLinkOrReparsePoint { path } => {
                write!(
                    formatter,
                    "profile discovery path must not be a link or reparse point: {}",
                    path.display()
                )
            }
            Self::ReadProfile { path, source } => {
                write!(
                    formatter,
                    "cannot read profile file {}: {source}",
                    path.display()
                )
            }
            Self::InvalidProfileSchema { path, source } => {
                write!(
                    formatter,
                    "invalid profile schema in {}: {source}",
                    path.display()
                )
            }
            Self::TaskNotEnabled { path } => write!(
                formatter,
                "task resources are not enabled in normal commands: {}",
                path.display()
            ),
            Self::InvalidTask {
                resource_id,
                reason,
            } => write!(formatter, "invalid task {resource_id}: {reason}"),
            Self::InvalidIdentifier {
                role,
                value,
                source,
            } => write!(formatter, "invalid {role} {value}: {source}"),
            Self::DuplicateProfileId { profile_id, files } => {
                write!(
                    formatter,
                    "duplicate discovered profile ID {profile_id} in {files:?}"
                )
            }
            Self::MissingRootProfile => formatter.write_str("no root profile was selected"),
            Self::RootProfileNotDiscovered { root_profile } => {
                write!(
                    formatter,
                    "selected root profile was not discovered: {root_profile}"
                )
            }
            Self::ParameterizedRoot { root_profile } => write!(
                formatter,
                "selected root profile {root_profile} must not declare parameters"
            ),
            Self::InvalidMigrationCandidate { root, reason } => write!(
                formatter,
                "migration candidate root {root} cannot be fully resolved: {reason}"
            ),
            Self::UncoveredMigrationProfiles { profiles } => write!(
                formatter,
                "migration profiles are not covered by any valid root closure: {}",
                profiles
                    .iter()
                    .map(ProfileId::as_str)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Self::ConflictingInstance { instance } => write!(
                formatter,
                "instance {instance} is reached with conflicting definition or bindings"
            ),
            Self::MissingParameterBinding {
                defining_profile,
                instance,
                parameter,
            } => write!(
                formatter,
                "profile {defining_profile} instance {instance} is missing binding {parameter}"
            ),
            Self::UnknownParameterBinding {
                defining_profile,
                instance,
                parameter,
            } => write!(
                formatter,
                "profile {defining_profile} instance {instance} has unknown binding {parameter}"
            ),
            Self::InvalidParameterBinding {
                defining_profile,
                instance,
                parameter,
                reason,
            } => write!(
                formatter,
                "profile {defining_profile} instance {instance} binding {parameter} {reason}"
            ),
            Self::UndeclaredParameterReference {
                defining_profile,
                instance,
                property,
                parameter,
            } => write!(
                formatter,
                "profile {defining_profile} instance {instance} property {property} references undeclared parameter {parameter}"
            ),
            Self::InvalidPropertyValue {
                defining_profile,
                instance,
                property,
                reason,
            } => write!(
                formatter,
                "profile {defining_profile} instance {instance} property {property} {reason}"
            ),
            Self::InvalidOrchestrationReference {
                reference,
                relation,
                reason,
            } => write!(
                formatter,
                "invalid {relation} reference {reference}: {reason}"
            ),
            Self::InvalidOrchestrationRelation {
                owner,
                reference,
                relation,
                reason,
            } => write!(
                formatter,
                "invalid {relation} relation from {owner} to {reference}: {reason}"
            ),
            Self::MissingIncludedProfile {
                including_profile,
                included_profile,
            } => write!(
                formatter,
                "profile {including_profile} includes undiscovered profile {included_profile}"
            ),
            Self::IncludeCycle { cycle } => write!(formatter, "profile include cycle: {cycle:?}"),
            Self::StoreVerification { store_id, source } => {
                write!(formatter, "invalid local store {store_id}: {source}")
            }
            Self::MissingStore {
                resource_id,
                store_id,
            } => write!(
                formatter,
                "resource {resource_id} references missing store {store_id}"
            ),
            Self::InvalidSourcePath { value } => write!(formatter, "invalid source path: {value}"),
            Self::SourceVerification {
                resource_id,
                source,
            } => write!(
                formatter,
                "resource {resource_id} has invalid source: {source}"
            ),
            Self::InvalidDirectoryCopyDefinition(error) => error.fmt(formatter),
            Self::DirectoryCopySource { path, source } => {
                write!(formatter, "invalid Directory Copy Source {path}: {source}")
            }
            Self::InvalidTargetPath { value } => write!(formatter, "invalid target path: {value}"),
            Self::TargetOutsideHome { target_path } => {
                write!(
                    formatter,
                    "target is outside the current home directory: {target_path}"
                )
            }
            Self::ProtectedTarget {
                target_path,
                protected_by,
            } => write!(
                formatter,
                "target {target_path} is protected {protected_by}"
            ),
            Self::TargetOverlapsProtectedPath {
                target_path,
                protected_path,
            } => write!(
                formatter,
                "Directory Copy Target {target_path} overlaps protected path {protected_path}"
            ),
            Self::UnsupportedFileOperation {
                resource_id,
                operation,
            } => write!(
                formatter,
                "resource {resource_id} uses {operation:?}, which is not executable in this implementation slice"
            ),
            Self::InvalidResolvedFileLink(error) => error.fmt(formatter),
            Self::InvalidResolvedDirectoryLink(error) => error.fmt(formatter),
            Self::DirectoryLinkApplyNotImplemented { resource_id } => write!(
                formatter,
                "directory-link application is not implemented for {resource_id}"
            ),
            Self::InvalidResolvedFileCopy(error) => error.fmt(formatter),
            Self::ReadCopySource { path, source } => {
                write!(formatter, "cannot read copy source {path}: {source}")
            }
            Self::InvalidContentFingerprint(error) => error.fmt(formatter),
            Self::InvalidDesired(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for ResolverError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::InvalidDirectoryCopyDefinition(source) => Some(source),
            Self::DirectoryCopySource { source, .. } => Some(source.as_ref()),
            Self::InvalidPath(error) => Some(error),
            Self::HomeDirectoryIo { source, .. } => Some(source),
            Self::ProfileDiscoveryIo { source, .. } | Self::ReadProfile { source, .. } => {
                Some(source)
            }
            Self::InvalidProfileSchema { source, .. } => Some(source),
            Self::InvalidIdentifier { source, .. } => Some(source),
            Self::StoreVerification { source, .. } | Self::SourceVerification { source, .. } => {
                Some(source)
            }
            Self::InvalidResolvedFileLink(error) => Some(error),
            Self::InvalidResolvedDirectoryLink(error) => Some(error),
            Self::DirectoryLinkApplyNotImplemented { .. } => None,
            Self::InvalidResolvedFileCopy(error) => Some(error),
            Self::ReadCopySource { source, .. } => Some(source),
            Self::InvalidContentFingerprint(error) => Some(error),
            Self::InvalidDesired(error) => Some(error),
            Self::EnvironmentConfigHasNoParent
            | Self::RuntimeConfigHasNoParent
            | Self::HomeDirectoryNotDirectory { .. }
            | Self::InvalidConfigurationPath { .. }
            | Self::ProfileDiscoveryNotDirectory { .. }
            | Self::ProfileDiscoveryLinkOrReparsePoint { .. }
            | Self::TaskNotEnabled { .. }
            | Self::InvalidTask { .. }
            | Self::DuplicateProfileId { .. }
            | Self::MissingRootProfile
            | Self::RootProfileNotDiscovered { .. }
            | Self::ParameterizedRoot { .. }
            | Self::InvalidMigrationCandidate { .. }
            | Self::UncoveredMigrationProfiles { .. }
            | Self::ConflictingInstance { .. }
            | Self::MissingParameterBinding { .. }
            | Self::UnknownParameterBinding { .. }
            | Self::InvalidParameterBinding { .. }
            | Self::UndeclaredParameterReference { .. }
            | Self::InvalidPropertyValue { .. }
            | Self::InvalidOrchestrationReference { .. }
            | Self::InvalidOrchestrationRelation { .. }
            | Self::MissingIncludedProfile { .. }
            | Self::IncludeCycle { .. }
            | Self::MissingStore { .. }
            | Self::InvalidSourcePath { .. }
            | Self::InvalidTargetPath { .. }
            | Self::TargetOutsideHome { .. }
            | Self::ProtectedTarget { .. }
            | Self::TargetOverlapsProtectedPath { .. }
            | Self::UnsupportedFileOperation { .. } => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::schema_generation::{CURRENT_MANAGED_GENERATION, current_profile};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;
    use crate::declaration::environment_config::EnvironmentConfig;

    static NEXT_WORKSPACE_ID: AtomicU64 = AtomicU64::new(0);

    struct TestWorkspace {
        root: PathBuf,
    }

    impl TestWorkspace {
        fn new() -> Self {
            let timestamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let unique_id = NEXT_WORKSPACE_ID.fetch_add(1, Ordering::Relaxed);
            let root = std::env::temp_dir().join(format!(
                "loadout-resolver-test-{}-{timestamp}-{unique_id}",
                std::process::id()
            ));
            fs::create_dir(&root).unwrap();

            Self { root }
        }

        fn path(&self, relative: &str) -> PathBuf {
            self.root.join(relative)
        }

        fn create_dir(&self, relative: &str) {
            fs::create_dir_all(self.path(relative)).unwrap();
        }

        fn write(&self, relative: &str, contents: &str) {
            let path = self.path(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, contents).unwrap();
        }

        fn context(&self) -> ResolverContext {
            self.create_dir("home");
            self.create_dir("config");
            self.create_dir("state");
            self.write("config/loadout.yaml", "schema_version: 1\n");
            self.write("config/config.yaml", "schema_version: 1\n");

            ResolverContext::new(
                self.path("home"),
                self.path("config/loadout.yaml"),
                self.path("config/config.yaml"),
                self.path("state"),
            )
            .unwrap()
        }
    }

    impl Drop for TestWorkspace {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn environment(
        default_profile: Option<&str>,
        discovery_paths: &[&str],
        store_path: &str,
    ) -> EnvironmentConfig {
        let default_profile = default_profile
            .map(|profile| format!("default_profile: {profile}\n"))
            .unwrap_or_default();
        let discovery_paths = discovery_paths
            .iter()
            .map(|path| format!("    - {path}\n"))
            .collect::<String>();
        EnvironmentConfig::parse(&format!(
            "schema_version: 2\n{default_profile}profile_discovery:\n  paths:\n{discovery_paths}stores:\n  dotfiles:\n    type: local\n    properties:\n      path: {store_path}\n"
        ))
        .unwrap()
    }

    fn environment_without_stores(
        default_profile: &str,
        discovery_paths: &[&str],
    ) -> EnvironmentConfig {
        let discovery_paths = discovery_paths
            .iter()
            .map(|path| format!("    - {path}\n"))
            .collect::<String>();
        EnvironmentConfig::parse(&format!(
            "schema_version: 2\ndefault_profile: {default_profile}\nprofile_discovery:\n  paths:\n{discovery_paths}stores: {{}}\n"
        ))
        .unwrap()
    }

    #[test]
    fn migration_inventory_uses_valid_root_closures_and_rejects_invalid_defaults() {
        let workspace = TestWorkspace::new();
        let context = workspace.context();
        workspace.create_dir("store");
        let environment = environment(Some("root"), &["../profiles"], "../store");
        let mut profiles = BTreeMap::new();
        let root = ProfileId::parse("root".to_owned()).unwrap();
        let child = ProfileId::parse("child".to_owned()).unwrap();
        profiles.insert(
            root.clone(),
            (
                ProfileDeclaration::parse_schema_seven("schema_version: 7\nid: root\nstages: { early: { after: [] } }\nincludes: [{ id: child, stage: early }]\nresources: {}\n").unwrap(),
                workspace.path("root.yaml"),
            ),
        );
        profiles.insert(
            child.clone(),
            (
                ProfileDeclaration::parse_schema_seven("schema_version: 7\nid: child\nresources:\n  item:\n    type: file\n    stage: early\n    properties: { kind: file, source: { store: dotfiles, path: item }, target: ~/.item, operation: link }\n").unwrap(),
                workspace.path("child.yaml"),
            ),
        );
        assert!(
            validate_migration_inventory(&context, &environment, &profiles, 6, Some("root"))
                .is_ok()
        );
        assert!(matches!(
            validate_migration_inventory(&context, &environment, &profiles, 6, Some("child")),
            Err(ResolverError::InvalidMigrationCandidate { root, .. }) if root == child
        ));
        profiles.remove(&root);
        assert!(matches!(
            validate_migration_inventory(&context, &environment, &profiles, 6, None),
            Err(ResolverError::UncoveredMigrationProfiles { profiles }) if profiles == vec![child]
        ));
    }

    #[test]
    fn migration_inventory_names_the_failing_candidate_root() {
        let workspace = TestWorkspace::new();
        let context = workspace.context();
        workspace.create_dir("store");
        let environment = environment(Some("root"), &["../profiles"], "../store");
        let root = ProfileId::parse("root".to_owned()).unwrap();
        let child = ProfileId::parse("child".to_owned()).unwrap();
        let profiles = BTreeMap::from([
            (
                root.clone(),
                (
                    ProfileDeclaration::parse_schema_seven("schema_version: 7\nid: root\nincludes: [{ id: child }]\nresources: {}\n").unwrap(),
                    workspace.path("root.yaml"),
                ),
            ),
            (
                child,
                (
                    ProfileDeclaration::parse_schema_seven("schema_version: 7\nid: child\nstages: { early: { after: [] } }\nresources: {}\n").unwrap(),
                    workspace.path("child.yaml"),
                ),
            ),
        ]);
        assert!(matches!(
            validate_migration_inventory(&context, &environment, &profiles, 6, Some("root")),
            Err(ResolverError::InvalidMigrationCandidate { root: failed, reason }) if failed == root && reason.contains("stages")
        ));
    }

    #[test]
    fn migration_inventory_skips_branch_with_descendant_phase_requirement() {
        let workspace = TestWorkspace::new();
        let context = workspace.context();
        workspace.create_dir("store");
        let environment = environment(Some("root"), &["../profiles"], "../store");
        let root = ProfileId::parse("root".to_owned()).unwrap();
        let branch = ProfileId::parse("branch".to_owned()).unwrap();
        let leaf = ProfileId::parse("leaf".to_owned()).unwrap();
        let profiles = BTreeMap::from([
            (
                root.clone(),
                (
                    ProfileDeclaration::parse_schema_seven("schema_version: 7\nid: root\nstages: { early: { after: [] } }\nincludes: [{ id: branch, stage: early }]\nresources: {}\n").unwrap(),
                    workspace.path("root.yaml"),
                ),
            ),
            (
                branch.clone(),
                (
                    ProfileDeclaration::parse_schema_seven("schema_version: 7\nid: branch\nincludes: [{ id: leaf }]\nresources: {}\n").unwrap(),
                    workspace.path("branch.yaml"),
                ),
            ),
            (
                leaf,
                (
                    ProfileDeclaration::parse_schema_seven("schema_version: 7\nid: leaf\nresources:\n  item:\n    type: file\n    stage: early\n    properties: { kind: file, source: { store: dotfiles, path: item }, target: ~/.item, operation: link }\n").unwrap(),
                    workspace.path("leaf.yaml"),
                ),
            ),
        ]);
        assert!(
            validate_migration_inventory(&context, &environment, &profiles, 6, Some("root"))
                .is_ok()
        );
        assert!(matches!(
            validate_migration_inventory(&context, &environment, &profiles, 6, Some("branch")),
            Err(ResolverError::InvalidMigrationCandidate { root: failed, .. }) if failed == branch
        ));
    }

    fn profile(id: &str, includes: &[&str], resources: &str) -> String {
        let includes = if includes.is_empty() {
            String::new()
        } else {
            let entries = includes
                .iter()
                .map(|include| format!("  - id: {include}\n"))
                .collect::<String>();
            format!("includes:\n{entries}")
        };
        format!(
            "schema_version: {CURRENT_MANAGED_GENERATION}\nid: {id}\n{includes}resources:\n{resources}"
        )
    }

    fn file_resource(resource_id: &str, source: &str, target: &str) -> String {
        format!(
            "  {resource_id}:\n    type: file\n    properties:\n      kind: file\n      source:\n        store: dotfiles\n        path: {source}\n      target: {target}\n      operation: link\n"
        )
    }

    fn schema_six_resource(id: &str, stage: Option<&str>, depends_on: &[&str]) -> String {
        let phase = stage
            .map(|value| format!("    stage: {value}\n"))
            .unwrap_or_default();
        let dependencies = if depends_on.is_empty() {
            String::new()
        } else {
            format!("    depends_on: [{}]\n", depends_on.join(", "))
        };
        format!(
            "  {id}:\n    type: file\n{phase}{dependencies}    properties:\n      kind: file\n      source: {{ store: dotfiles, path: file }}\n      target: ~/.{id}\n      operation: link\n"
        )
    }

    fn schema_six_orchestration(
        root: &str,
        docs: &[(&str, String)],
    ) -> Result<ResolvedOrchestration, ResolverError> {
        let profiles = docs
            .iter()
            .map(|(name, yaml)| {
                let id = ProfileId::parse(*name).unwrap();
                let declaration = ProfileDeclaration::parse(yaml).unwrap();
                (
                    id,
                    DiscoveredProfile {
                        declared_path: std::env::temp_dir().join(format!("{name}.yaml")),
                        declaration,
                        file_path: ResolvedPath::new(
                            std::env::temp_dir().join(format!("{name}.yaml")),
                        )
                        .unwrap(),
                    },
                )
            })
            .collect::<BTreeMap<_, _>>();
        let root = ProfileId::parse(root).unwrap();
        let instances = compose_instances(&root, &profiles)?;
        resolve_orchestration(&instances, &profiles)
    }

    #[test]
    fn schema_six_root_phases_override_nested_subtrees_and_local_fallback() {
        let root = format!(
            "schema_version: {CURRENT_MANAGED_GENERATION}\nid: root\nstages:\n  early: {{ after: [] }}\n  late: {{ after: [early] }}\nincludes:\n  - {{ id: child, as: child, stage: early }}\nresources:\n{}",
            schema_six_resource("own", Some("late"), &[])
        );
        let child = format!(
            "schema_version: {CURRENT_MANAGED_GENERATION}\nid: child\nincludes:\n  - {{ id: leaf, as: leaf, stage: late }}\nresources:\n{}",
            schema_six_resource("item", Some("late"), &[])
        );
        let leaf = format!(
            "schema_version: {CURRENT_MANAGED_GENERATION}\nid: leaf\nresources:\n{}",
            schema_six_resource("item", Some("late"), &[])
        );
        let result =
            schema_six_orchestration("root", &[("root", root), ("child", child), ("leaf", leaf)])
                .unwrap();
        assert_eq!(
            result.stages().iter().map(|s| s.id()).collect::<Vec<_>>(),
            ["stage/root/early", "stage/root/late"]
        );
        for id in ["root/child/item", "root/child/leaf/item"] {
            let item = result
                .resources()
                .iter()
                .find(|r| r.resource_id().as_str() == id)
                .unwrap();
            assert_eq!(item.stage(), Some("stage/root/early"));
            assert_eq!(
                item.stage_source(),
                Some("profile=root; include_path=root/child; field=includes.stage; resource=item")
            );
        }
        assert_eq!(
            result
                .resources()
                .iter()
                .find(|r| r.resource_id().as_str() == "root/own")
                .unwrap()
                .stage(),
            Some("stage/root/late")
        );
    }

    #[test]
    fn schema_six_rejects_child_phases_and_missing_root_phases() {
        let root =
            current_profile!("\nid: root\nincludes: [{ id: child }]\nresources: {}\n").to_owned();
        let child = format!(
            "schema_version: {CURRENT_MANAGED_GENERATION}\nid: child\nstages:\n  early: {{ after: [] }}\nresources:\n{}",
            schema_six_resource("item", Some("early"), &[])
        );
        assert!(
            schema_six_orchestration("root", &[("root", root.clone()), ("child", child.clone())])
                .is_err()
        );
        assert!(schema_six_orchestration("child", &[("child", child)]).is_ok());
        let empty_stage_child =
            current_profile!("\nid: child\nstages: {}\nresources: {}\n").to_owned();
        assert!(
            schema_six_orchestration(
                "root",
                &[
                    (
                        "root",
                        current_profile!("\nid: root\nincludes: [{ id: child }]\nresources: {}\n")
                            .to_owned()
                    ),
                    ("child", empty_stage_child)
                ]
            )
            .is_err()
        );
        let child = format!(
            "schema_version: {CURRENT_MANAGED_GENERATION}\nid: child\nresources:\n{}",
            schema_six_resource("item", Some("early"), &[])
        );
        assert!(
            schema_six_orchestration("root", &[("root", root), ("child", child.clone())]).is_err()
        );
        assert!(schema_six_orchestration("child", &[("child", child)]).is_err());
    }

    #[test]
    fn schema_six_repeated_paths_check_membership_and_stable_provenance() {
        let leaf = format!(
            "schema_version: {CURRENT_MANAGED_GENERATION}\nid: leaf\nresources:\n{}",
            schema_six_resource("item", Some("early"), &[])
        );
        let root = current_profile!("\nid: root\nstages:\n  early: { after: [] }\n  late: { after: [] }\nincludes:\n  - { id: leaf, as: shared, stage: early }\n  - { id: leaf, as: shared }\nresources: {}\n").to_owned();
        let result =
            schema_six_orchestration("root", &[("root", root), ("leaf", leaf.clone())]).unwrap();
        let item = &result.resources()[0];
        assert_eq!(item.stage(), Some("stage/root/early"));
        assert_eq!(
            item.stage_source(),
            Some("profile=root; include_path=root/shared; field=includes.stage; resource=item")
        );
        let conflict = current_profile!("\nid: root\nstages:\n  early: { after: [] }\n  late: { after: [] }\nincludes:\n  - { id: leaf, as: shared, stage: early }\n  - { id: leaf, as: shared, stage: late }\nresources: {}\n").to_owned();
        assert!(matches!(
            schema_six_orchestration("root", &[("root", conflict), ("leaf", leaf)]),
            Err(ResolverError::InvalidOrchestrationRelation {
                relation: "effective stage",
                ..
            })
        ));
    }

    #[test]
    fn schema_six_equal_nested_assignment_prefers_lexical_alias_path() {
        let leaf = format!(
            "schema_version: {CURRENT_MANAGED_GENERATION}\nid: leaf\nresources:\n{}",
            schema_six_resource("item", Some("early"), &[])
        );
        let branch = current_profile!(
            "\nid: branch\nincludes: [{ id: leaf, as: nested, stage: early }]\nresources: {}\n"
        )
        .to_owned();
        let root = |reverse: bool| {
            let includes = if reverse {
                "  - { id: branch, as: branch }\n  - { id: branch, as: branch, stage: early }"
            } else {
                "  - { id: branch, as: branch, stage: early }\n  - { id: branch, as: branch }"
            };
            format!(
                "schema_version: {CURRENT_MANAGED_GENERATION}\nid: root\nstages:\n  early: {{ after: [] }}\nincludes:\n{includes}\nresources: {{}}\n"
            )
        };
        for reverse in [false, true] {
            let result = schema_six_orchestration(
                "root",
                &[
                    ("root", root(reverse)),
                    ("branch", branch.clone()),
                    ("leaf", leaf.clone()),
                ],
            )
            .unwrap();
            let item = result
                .resources()
                .iter()
                .find(|r| r.resource_id().as_str() == "root/branch/nested/item")
                .unwrap();
            assert_eq!(
                item.stage_source(),
                Some("profile=root; include_path=root/branch; field=includes.stage; resource=item")
            );
        }
    }

    #[test]
    fn schema_six_rejects_invalid_overridden_stage_and_parent_alias_ambiguity() {
        let child = format!(
            "schema_version: {CURRENT_MANAGED_GENERATION}\nid: child\nresources:\n{}",
            schema_six_resource("item", Some("bad/name"), &[])
        );
        let root = current_profile!("\nid: root\nstages:\n  early: { after: [] }\nincludes: [{ id: child, stage: early }]\nresources: {}\n").to_owned();
        assert!(schema_six_orchestration("root", &[("root", root), ("child", child)]).is_err());
        let child = format!(
            "schema_version: {CURRENT_MANAGED_GENERATION}\nid: child\nresources:\n{}",
            schema_six_resource("item", None, &[])
        );
        let root = format!(
            "schema_version: {CURRENT_MANAGED_GENERATION}\nid: root\nincludes:\n  - {{ id: child, as: same }}\n  - {{ id: child, as: same }}\nresource_dependencies:\n  - {{ before: same/item, after: own }}\nresources:\n{}",
            schema_six_resource("own", None, &[])
        );
        assert!(matches!(
            schema_six_orchestration("root", &[("root", root), ("child", child)]),
            Err(ResolverError::InvalidOrchestrationReference {
                reason: "has an ambiguous include alias",
                ..
            })
        ));
    }

    #[test]
    fn schema_six_parent_dependencies_are_canonical_and_duplicates_reject() {
        let child = format!(
            "schema_version: {CURRENT_MANAGED_GENERATION}\nid: child\nresources:\n{}",
            schema_six_resource("item", None, &[])
        );
        let root = format!(
            "schema_version: {CURRENT_MANAGED_GENERATION}\nid: root\nincludes: [{{ id: child, as: one }}]\nresource_dependencies:\n  - {{ before: one/item, after: own }}\nresources:\n{}",
            schema_six_resource("own", None, &[])
        );
        let result =
            schema_six_orchestration("root", &[("root", root.clone()), ("child", child.clone())])
                .unwrap();
        let own = result
            .resources()
            .iter()
            .find(|r| r.resource_id().as_str() == "root/own")
            .unwrap();
        assert_eq!(
            own.depends_on()
                .iter()
                .map(|i| i.as_str())
                .collect::<Vec<_>>(),
            ["root/one/item"]
        );
        assert!(own.dependency_sources()[0].1.contains("one/item -> own"));
        let duplicate = root.replace(
            "  - { before: one/item, after: own }",
            "  - { before: one/item, after: own }\n  - { before: one/item, after: own }",
        );
        assert!(
            schema_six_orchestration("root", &[("root", duplicate), ("child", child.clone())])
                .is_err()
        );
        let qualified = format!(
            "schema_version: {CURRENT_MANAGED_GENERATION}\nid: root\nincludes: [{{ id: child, as: one }}]\nresources:\n{}",
            schema_six_resource("own", None, &["one/item"])
        );
        assert!(
            schema_six_orchestration("root", &[("root", qualified), ("child", child)]).is_err()
        );
    }

    #[test]
    fn schema_six_stage_graph_and_parent_reference_rejections() {
        for stages in [
            "stages:\n  a: { after: [a] }\n",
            "stages:\n  a: { after: [b] }\n  b: { after: [a] }\n",
            "stages:\n  a: { after: [b, b] }\n  b: { after: [] }\n",
            "stages:\n  a: { after: [missing] }\n",
        ] {
            let root = format!(
                "schema_version: {CURRENT_MANAGED_GENERATION}\nid: root\n{stages}resources: {{}}\n"
            );
            assert!(schema_six_orchestration("root", &[("root", root)]).is_err());
        }
        let child = format!(
            "schema_version: {CURRENT_MANAGED_GENERATION}\nid: child\nresources:\n{}",
            schema_six_resource("item", None, &[])
        );
        for before in [
            "root/one/item",
            "missing/item",
            "one/missing",
            "../one/item",
            "one/item/extra",
        ] {
            let root = format!(
                "schema_version: {CURRENT_MANAGED_GENERATION}\nid: root\nincludes: [{{ id: child, as: one }}]\nresource_dependencies: [{{ before: {before}, after: own }}]\nresources:\n{}",
                schema_six_resource("own", None, &[])
            );
            assert!(
                schema_six_orchestration("root", &[("root", root), ("child", child.clone())])
                    .is_err(),
                "{before}"
            );
        }
    }

    #[test]
    fn schema_six_permutations_keep_canonical_order_and_sources() {
        let child = format!(
            "schema_version: {CURRENT_MANAGED_GENERATION}\nid: child\nresources:\n{}",
            schema_six_resource("item", None, &[])
        );
        let make_root = |reverse: bool| {
            let includes = if reverse {
                "  - { id: child, as: second }\n  - { id: child, as: first }"
            } else {
                "  - { id: child, as: first }\n  - { id: child, as: second }"
            };
            let stages = if reverse {
                "  late: { after: [early] }\n  early: { after: [] }"
            } else {
                "  early: { after: [] }\n  late: { after: [early] }"
            };
            format!(
                "schema_version: {CURRENT_MANAGED_GENERATION}\nid: root\nstages:\n{stages}\nincludes:\n{includes}\nresource_dependencies:\n  - {{ before: first/item, after: second/item }}\nresources:\n{}",
                schema_six_resource("own", Some("late"), &[])
            )
        };
        let left = schema_six_orchestration(
            "root",
            &[("root", make_root(false)), ("child", child.clone())],
        )
        .unwrap();
        let right =
            schema_six_orchestration("root", &[("root", make_root(true)), ("child", child)])
                .unwrap();
        assert_eq!(left, right);
    }

    #[test]
    fn schema_six_parent_paths_follow_nested_edges_and_reject_sibling_capture() {
        let leaf = format!(
            "schema_version: {CURRENT_MANAGED_GENERATION}\nid: leaf\nresources:\n{}",
            schema_six_resource("item", None, &[])
        );
        let branch = format!(
            "schema_version: {CURRENT_MANAGED_GENERATION}\nid: branch\nincludes: [{{ id: leaf, as: nested }}]\nresources:\n{}",
            schema_six_resource("own", None, &[])
        );
        let root = current_profile!("\nid: root\nincludes: [{ id: branch, as: branch }]\nresource_dependencies: [{ before: branch/nested/item, after: branch/own }]\nresources: {}\n").to_owned();
        let resolved = schema_six_orchestration(
            "root",
            &[
                ("root", root),
                ("branch", branch.clone()),
                ("leaf", leaf.clone()),
            ],
        )
        .unwrap();
        let own = resolved
            .resources()
            .iter()
            .find(|r| r.resource_id().as_str() == "root/branch/own")
            .unwrap();
        assert_eq!(
            own.depends_on()
                .iter()
                .map(|id| id.as_str())
                .collect::<Vec<_>>(),
            ["root/branch/nested/item"]
        );
        let sibling = format!(
            "schema_version: {CURRENT_MANAGED_GENERATION}\nid: branch\nincludes: [{{ id: leaf, as: nested }}]\nresource_dependencies: [{{ before: root/other/item, after: own }}]\nresources:\n{}",
            schema_six_resource("own", None, &[])
        );
        let root = current_profile!("\nid: root\nincludes: [{ id: branch, as: branch }, { id: leaf, as: other }]\nresources: {}\n").to_owned();
        assert!(
            schema_six_orchestration(
                "root",
                &[("root", root), ("branch", sibling), ("leaf", leaf.clone())]
            )
            .is_err()
        );
        let same_instance = format!(
            "schema_version: {CURRENT_MANAGED_GENERATION}\nid: root\nresource_dependencies: [{{ before: first, after: second }}]\nresources:\n{}{}",
            schema_six_resource("first", None, &[]),
            schema_six_resource("second", None, &[])
        );
        assert!(schema_six_orchestration("root", &[("root", same_instance)]).is_err());
        let root_alias = current_profile!("\nid: root\nincludes: [{ id: leaf, as: root }]\nresource_dependencies: [{ before: root/item, after: own }]\nresources:\n  own:\n    type: file\n    properties:\n      kind: file\n      source: { store: dotfiles, path: file }\n      target: ~/.own\n      operation: link\n").to_owned();
        assert!(schema_six_orchestration("root", &[("root", root_alias), ("leaf", leaf)]).is_err());
    }

    #[test]
    fn resolver_canonicalizes_root_phases_and_parent_dependencies() {
        let workspace = TestWorkspace::new();
        workspace.write("store/base", "base");
        workspace.write("store/root", "root");
        workspace.write(
            "profiles/base.yaml",
            current_profile!("\nid: base\nresources:\n  config:\n    type: file\n    stage: prepare\n    properties:\n      kind: file\n      source: { store: dotfiles, path: base }\n      target: ~/.base\n      operation: link\n"),
        );
        workspace.write(
            "profiles/root.yaml",
            current_profile!("\nid: root\nincludes:\n  - { id: base, as: first }\nstages:\n  prepare: { after: [] }\n  deploy: { after: [prepare] }\nresource_dependencies: [{ before: first/config, after: managed }]\nresources:\n  managed:\n    type: file\n    stage: deploy\n    properties:\n      kind: file\n      source: { store: dotfiles, path: root }\n      target: ~/.root\n      operation: link\n"),
        );

        let resolved = resolve(
            &workspace.context(),
            &environment(Some("root"), &["../profiles"], "../store"),
            None,
        )
        .unwrap();

        assert_eq!(
            resolved
                .orchestration()
                .stages()
                .iter()
                .map(|stage| (stage.id(), stage.after()))
                .collect::<Vec<_>>(),
            vec![
                ("stage/root/deploy", &["stage/root/prepare".to_owned()][..]),
                ("stage/root/prepare", &[][..]),
            ]
        );
        let managed = resolved
            .orchestration()
            .resources()
            .iter()
            .find(|resource| resource.resource_id().as_str() == "root/managed")
            .unwrap();
        assert_eq!(managed.stage(), Some("stage/root/deploy"));
        assert_eq!(
            managed
                .depends_on()
                .iter()
                .map(|resource| resource.as_str())
                .collect::<Vec<_>>(),
            ["root/first/config"]
        );
    }

    #[test]
    fn resolver_uses_exact_nested_instance_namespaces_for_prerequisites() {
        let workspace = TestWorkspace::new();
        workspace.write("store/theme", "theme");
        workspace.write("store/root", "root");
        workspace.write(
            "profiles/theme.yaml",
            current_profile!("\nid: theme\nresources:\n  config:\n    type: file\n    stage: prepare\n    properties:\n      kind: file\n      source: { store: dotfiles, path: theme }\n      target: ~/.theme\n      operation: link\n"),
        );
        workspace.write(
            "profiles/editor.yaml",
            current_profile!(
                "\nid: editor\nincludes:\n  - { id: theme, as: theme }\nresources: {}\n"
            ),
        );
        workspace.write(
            "profiles/root.yaml",
            current_profile!("\nid: root\nincludes:\n  - { id: editor, as: editor }\nstages:\n  prepare: { after: [] }\n  deploy: { after: [prepare] }\nresource_dependencies: [{ before: editor/theme/config, after: managed }]\nresources:\n  managed:\n    type: file\n    stage: deploy\n    properties:\n      kind: file\n      source: { store: dotfiles, path: root }\n      target: ~/.root\n      operation: link\n"),
        );

        let resolved = resolve(
            &workspace.context(),
            &environment(Some("root"), &["../profiles"], "../store"),
            None,
        )
        .unwrap();

        assert_eq!(
            resolved
                .orchestration()
                .stages()
                .iter()
                .map(|stage| (stage.id(), stage.after()))
                .collect::<Vec<_>>(),
            vec![
                ("stage/root/deploy", &["stage/root/prepare".to_owned()][..]),
                ("stage/root/prepare", &[][..]),
            ]
        );
        let managed = resolved
            .orchestration()
            .resources()
            .iter()
            .find(|resource| resource.resource_id().as_str() == "root/managed")
            .unwrap();
        assert_eq!(
            managed
                .depends_on()
                .iter()
                .map(FullyQualifiedResourceId::as_str)
                .collect::<Vec<_>>(),
            ["root/editor/theme/config"]
        );
    }

    #[test]
    fn resolver_rejects_qualified_resource_stage_before_store_resolution() {
        let workspace = TestWorkspace::new();
        workspace.write(
            "profiles/root.yaml",
            current_profile!("\nid: root\nstages:\n  local: { after: [] }\nresources:\n  managed:\n    type: file\n    stage: root/local\n    properties:\n      kind: file\n      source: { store: dotfiles, path: missing }\n      target: ~/.root\n      operation: link\n"),
        );

        let error = resolve(
            &workspace.context(),
            &environment(Some("root"), &["../profiles"], "../missing-store"),
            None,
        )
        .unwrap_err();

        assert!(
            matches!(
                error,
                ResolverError::InvalidOrchestrationReference { relation, reason, .. }
                    if relation == "resource stage" && reason == "must be a local identifier"
            ),
            "{error:?}"
        );
    }

    #[test]
    fn resolver_rejects_invalid_orchestration_before_store_resolution() {
        let workspace = TestWorkspace::new();
        workspace.write(
            "profiles/root.yaml",
            current_profile!("\nid: root\nstages:\n  first: { after: [missing] }\nresources: {}\n"),
        );

        let error = resolve(
            &workspace.context(),
            &environment(Some("root"), &["../profiles"], "../missing-store"),
            None,
        )
        .unwrap_err();

        assert!(
            matches!(
                &error,
                ResolverError::InvalidOrchestrationReference { reference, relation, .. }
                    if reference == "missing" && *relation == "stage after"
            ),
            "{error:?}"
        );
    }

    #[test]
    fn resolver_discovers_composes_and_binds_verified_resources_without_target_inspection() {
        let workspace = TestWorkspace::new();
        workspace.write("store/git/config", "[user]\nname = Example\n");
        workspace.write("store/zsh/zshrc", "setopt autocd\n");
        workspace.write(
            "profiles/base.yaml",
            &profile(
                "base",
                &[],
                &file_resource("git", "git/config", "~/.gitconfig"),
            ),
        );
        workspace.write(
            "profiles/common.yaml",
            &profile(
                "common",
                &[],
                &file_resource("zsh", "zsh/zshrc", "~/.zshrc"),
            ),
        );
        workspace.write(
            "profiles/workstation.yaml",
            &profile(
                "workstation",
                &["base", "common", "base"],
                &file_resource("shell", "zsh/zshrc", "~/.uncreated/shellrc"),
            ),
        );
        let context = workspace.context();
        let environment = environment(Some("workstation"), &["../profiles"], "../store");
        let uncreated_target_parent = workspace.path("home/.uncreated");

        let resolved = resolve_for_apply(&context, &environment, None).unwrap();
        let desired = resolved.desired();

        assert_eq!(desired.root_profile().as_str(), "workstation");
        assert_eq!(
            desired
                .resources()
                .iter()
                .map(|resource| resource.resource_id().as_str())
                .collect::<Vec<_>>(),
            [
                "workstation/base/git",
                "workstation/common/zsh",
                "workstation/shell"
            ]
        );
        let canonical_source = ResolvedPath::from_platform_canonicalized(
            fs::canonicalize(workspace.path("store/git/config")).unwrap(),
        )
        .unwrap();
        assert_eq!(desired.resources()[0].source_path(), &canonical_source);
        assert_eq!(
            resolved
                .verified_sources()
                .get(&FullyQualifiedResourceId::parse("workstation/base/git").unwrap())
                .unwrap()
                .path(),
            &canonical_source
        );
        assert_eq!(
            desired.resources()[2].target_path().as_ref(),
            workspace.path("home/.uncreated/shellrc")
        );
        assert!(
            !uncreated_target_parent.exists(),
            "resolver must not inspect or create target parents"
        );
    }

    #[test]
    fn resolver_substitutes_a_nested_include_binding_into_its_named_instance() {
        let workspace = TestWorkspace::new();
        workspace.write("store/git/config", "content");
        workspace.write(
            "profiles/base.yaml",
            current_profile!("\nid: base\nparameters: { target: string }\nresources:\n  git:\n    type: file\n    properties:\n      kind: file\n      source: { store: dotfiles, path: git/config }\n      target: { parameter: target }\n      operation: link\n"),
        );
        workspace.write(
            "profiles/parent.yaml",
            current_profile!("\nid: parent\nparameters: { target: string }\nincludes:\n  - id: base\n    as: named-base\n    with: { target: { parameter: target } }\nresources: {}\n"),
        );
        workspace.write(
            "profiles/workstation.yaml",
            current_profile!("\nid: workstation\nincludes:\n  - id: parent\n    as: named-parent\n    with: { target: ~/.gitconfig }\nresources: {}\n"),
        );
        let resolved = resolve(
            &workspace.context(),
            &environment(Some("workstation"), &["../profiles"], "../store"),
            None,
        )
        .unwrap();
        assert_eq!(
            resolved.resources()[0].resource_id().as_str(),
            "workstation/named-parent/named-base/git"
        );
        assert_eq!(
            resolved.resources()[0].target_path().as_ref(),
            workspace.path("home/.gitconfig")
        );
    }

    #[test]
    fn resolver_substitutes_source_path_and_defaults_parameterized_alias() {
        let workspace = TestWorkspace::new();
        workspace.write("store/git/work", "content");
        workspace.write(
            "profiles/reusable.yaml",
            current_profile!("\nid: reusable\nparameters: { source-path: string, target: string }\nresources:\n  config:\n    type: file\n    properties:\n      kind: file\n      source: { store: dotfiles, path: { parameter: source-path } }\n      target: { parameter: target }\n      operation: link\n"),
        );
        workspace.write(
            "profiles/workstation.yaml",
            current_profile!("\nid: workstation\nincludes:\n  - id: reusable\n    with: { source-path: git/work, target: ~/.gitconfig }\nresources: {}\n"),
        );
        let environment = environment(Some("workstation"), &["../profiles"], "../store");
        let resolved = resolve(&workspace.context(), &environment, None).unwrap();
        assert_eq!(
            resolved.resources()[0].resource_id().as_str(),
            "workstation/reusable/config"
        );
        assert_eq!(
            resolved.resources()[0].source_path().as_ref(),
            workspace.path("store/git/work")
        );

        workspace.write(
            "profiles/workstation.yaml",
            current_profile!("\nid: workstation\nincludes:\n  - id: reusable\n    with: { source-path: git/work, target: ~/.gitconfig }\n  - id: reusable\n    as: second\n    with: { source-path: git/work, target: ~/.gitconfig-second }\nresources: {}\n"),
        );
        let resolved = resolve(&workspace.context(), &environment, None).unwrap();
        assert_eq!(resolved.resources().len(), 2);
        assert_eq!(
            resolved.resources()[1].resource_id().as_str(),
            "workstation/second/config"
        );

        workspace.write(
            "profiles/workstation.yaml",
            current_profile!("\nid: workstation\nincludes:\n  - id: reusable\n    with: { source-path: git/work, target: ~/.gitconfig }\n  - id: reusable\n    with: { source-path: git/work, target: ~/.gitconfig-second }\nresources: {}\n"),
        );
        assert!(matches!(
            resolve(&workspace.context(), &environment, None),
            Err(ResolverError::ConflictingInstance { .. })
        ));

        workspace.write(
            "profiles/workstation.yaml",
            current_profile!("\nid: workstation\nincludes:\n  - id: reusable\n    with: { source-path: ../outside, target: ~/.gitconfig }\nresources: {}\n"),
        );
        assert!(matches!(
            resolve(&workspace.context(), &environment, None),
            Err(ResolverError::InvalidSourcePath { .. })
        ));
    }

    #[test]
    fn declaration_inspection_preserves_unbound_property_references() {
        let workspace = TestWorkspace::new();
        workspace.write(
            "profiles/base.yaml",
            current_profile!("\nid: base\nparameters: { kind: string, operation: string, target: string }\nresources:\n  config:\n    type: file\n    properties:\n      kind: { parameter: kind }\n      source: { store: dotfiles, path: config }\n      target: { parameter: target }\n      operation: { parameter: operation }\n"),
        );

        let profiles = declared_profiles(
            &workspace.context(),
            &environment_without_stores("base", &["../profiles"]),
        )
        .unwrap();

        let resource = &profiles[0].resources()[0];
        assert_eq!(
            resource.kind_value(),
            &DeclaredPropertyValue::Reference {
                parameter: "kind".to_owned(),
            }
        );
        assert_eq!(
            resource.operation_value(),
            &DeclaredPropertyValue::Reference {
                parameter: "operation".to_owned(),
            }
        );
        assert_eq!(
            resource.target_value(),
            &DeclaredPropertyValue::Reference {
                parameter: "target".to_owned(),
            }
        );
        assert_eq!(resource.target_path(), "{ parameter: target }");
    }

    #[test]
    fn resolver_rejects_parameterized_root_and_conflicting_instance_bindings() {
        let workspace = TestWorkspace::new();
        workspace.write("store/git/config", "content");
        workspace.write(
            "profiles/base.yaml",
            current_profile!("\nid: base\nparameters: { target: string }\nresources: {}\n"),
        );
        let base_environment = environment(Some("base"), &["../profiles"], "../store");
        assert!(matches!(
            resolve(&workspace.context(), &base_environment, None),
            Err(ResolverError::ParameterizedRoot { .. })
        ));

        workspace.write(
            "profiles/workstation.yaml",
            current_profile!("\nid: workstation\nincludes:\n  - id: base\n    as: shared\n    with: { target: ~/.one }\n  - id: base\n    as: shared\n    with: { target: ~/.two }\nresources: {}\n"),
        );
        let environment = environment(Some("workstation"), &["../profiles"], "../store");
        assert!(matches!(
            resolve(&workspace.context(), &environment, None),
            Err(ResolverError::ConflictingInstance { .. })
        ));
    }

    #[test]
    fn discovered_roots_excludes_parameterized_profiles_but_validates_their_declarations() {
        let workspace = TestWorkspace::new();
        workspace.write(
            "profiles/reusable.yaml",
            current_profile!("\nid: reusable\nparameters: { target: string }\nresources: {}\n"),
        );
        workspace.write(
            "profiles/root.yaml",
            current_profile!("\nid: root\nresources: {}\n"),
        );
        let roots = discovered_roots(
            &workspace.context(),
            &environment_without_stores("root", &["../profiles"]),
        )
        .unwrap();

        assert_eq!(
            roots.iter().map(ProfileId::as_str).collect::<Vec<_>>(),
            ["root"]
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    #[cfg_attr(target_os = "macos", ignore = "run during native APFS conformance")]
    fn directory_copy_candidate_composes_and_fingerprints_only_the_source() {
        let workspace = TestWorkspace::new();
        workspace.write("store/tree/settings", "before");
        workspace.create_dir("store/tree/empty");
        // A regular file cannot serve as a Target parent and still permits Source-only validation.
        workspace.write("home/not-directory", "keep");
        let context = workspace.context();
        let environment = environment(Some("root"), &["../profiles"], "../store");
        workspace.write(
            "profiles/part.yaml",
            r#"
schema_version: 10
id: part
parameters: { kind: string, operation: string, source: string, target: string }
resources:
  config:
    type: file
    properties:
      kind: { parameter: kind }
      operation: { parameter: operation }
      source: { store: dotfiles, path: { parameter: source } }
      target: { parameter: target }
"#,
        );
        let profile = r#"
schema_version: 10
id: root
stages: { first: { after: [] }, second: { after: [first] } }
includes:
  - id: part
    as: nested
    stage: second
    with: { kind: directory, operation: copy, source: tree, target: ~/not-directory/child }
resources:
  before:
    type: file
    stage: first
    properties: { kind: file, operation: link, source: { store: dotfiles, path: missing }, target: ~/elsewhere }
resource_dependencies: [{ before: before, after: nested/config }]
"#;
        workspace.write("profiles/root.yaml", profile);

        let _forbid_target = crate::test_support::forbid_target_inspection();
        if CURRENT_MANAGED_GENERATION == 7 {
            assert!(matches!(
                resolve(&context, &environment, None),
                Err(ResolverError::InvalidProfileSchema {
                    source: ProfileParseError::UnsupportedSchema {
                        actual: 8,
                        expected: 7
                    },
                    ..
                })
            ));
        }
        let candidate = directory_copy::resolve_candidate(&context, &environment, None).unwrap();
        let copy = &candidate.directory_copies[0];
        assert_eq!(copy.resource_id.as_str(), "root/nested/config");
        let canonical_home = ResolvedPath::from_platform_canonicalized(
            fs::canonicalize(workspace.path("home")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            copy.definition.target_path.as_path(),
            canonical_home.as_path().join("not-directory").join("child")
        );
        assert_eq!(copy.source_tree.entries().len(), 3);
        assert_eq!(candidate.store_roots.len(), 1);
        assert_ne!(
            candidate.existing.desired().orchestration(),
            &ResolvedOrchestration::default()
        );
        let definition =
            crate::domain::hashes::directory_copy_definition_hash(&copy.definition).unwrap();
        let desired = candidate.desired_hash().unwrap();
        let existing_definition =
            crate::domain::hashes::desired_hash(candidate.existing.desired()).unwrap();

        workspace.write("store/tree/settings", "different");
        workspace.write(
            "profiles/root.yaml",
            &profile.replace("stage: second", "stage: first").replace(
                "resource_dependencies: [{ before: before, after: nested/config }]",
                "",
            ),
        );
        let modified = directory_copy::resolve_candidate(&context, &environment, None).unwrap();
        let new = &modified.directory_copies[0];
        assert_ne!(
            copy.source_tree.fingerprint(),
            new.source_tree.fingerprint()
        );
        assert_ne!(
            candidate.existing.desired().orchestration(),
            modified.existing.desired().orchestration()
        );
        assert_eq!(
            crate::domain::hashes::directory_copy_definition_hash(&new.definition).unwrap(),
            definition
        );
        assert_eq!(modified.desired_hash().unwrap(), desired);
        assert_eq!(
            crate::domain::hashes::desired_hash(modified.existing.desired()).unwrap(),
            existing_definition
        );

        workspace.write(
            "profiles/root.yaml",
            &profile.replace("~/not-directory/child", "~/"),
        );
        assert!(matches!(
            directory_copy::resolve_candidate(&context, &environment, None),
            Err(ResolverError::InvalidTargetPath { .. })
        ));

        workspace.write(
            "profiles/root.yaml",
            &profile.replace("~/not-directory/child", r#""~/has\0nul""#),
        );
        assert!(matches!(
            directory_copy::resolve_candidate(&context, &environment, None),
            Err(ResolverError::InvalidDirectoryCopyDefinition(_) | ResolverError::InvalidPath(_))
        ));
    }

    #[test]
    fn directory_copy_candidate_rejects_missing_target_overlap_before_source_resolution() {
        let workspace = TestWorkspace::new();
        let context = workspace.context();
        let environment = environment(Some("base"), &["../profiles"], "../missing-store");
        let profile = |tree: &str, file: &str| {
            format!(
                r#"
schema_version: 10
id: base
resources:
  file:
    type: file
    properties: {{ kind: file, operation: link, source: {{ store: dotfiles, path: file }}, target: {file} }}
  tree:
    type: file
    properties: {{ kind: directory, operation: copy, source: {{ store: dotfiles, path: tree }}, target: {tree} }}
"#
            )
        };

        let _forbid_target = crate::test_support::forbid_target_inspection();
        for (tree, file) in [
            ("~/target", "~/target/child"),
            ("~/target/child", "~/target"),
        ] {
            workspace.write("profiles/base.yaml", &profile(tree, file));
            let result = directory_copy::resolve_candidate(&context, &environment, None);
            assert!(matches!(
                result,
                Err(ResolverError::InvalidDesired(ResolvedDesiredError::OverlappingTargets {
                    first_resource_id, second_resource_id, ..
                })) if first_resource_id.as_str() == "base/tree" && second_resource_id.as_str() == "base/file"
            ));
        }
        workspace.write("profiles/base.yaml", &profile("~/target", "~/target"));
        assert!(matches!(
            directory_copy::resolve_candidate(&context, &environment, None),
            Err(ResolverError::InvalidDesired(
                ResolvedDesiredError::DuplicateTarget { .. }
            ))
        ));
        workspace.write("profiles/base.yaml", &profile("~/target", "~/target-other"));
        assert!(matches!(
            directory_copy::resolve_candidate(&context, &environment, None),
            Err(ResolverError::StoreVerification { .. })
        ));
    }

    #[test]
    fn directory_copy_candidate_rejects_lexical_overlap_with_protected_paths() {
        let workspace = TestWorkspace::new();
        workspace.write(
            "home/profile-area/profiles/unselected.yaml",
            "schema_version: 10\nid: unselected\nresources: {}\n",
        );
        let context = ResolverContext::new(
            workspace.path("home"),
            workspace.path("home/runtime-area/runtime/loadout.yaml"),
            workspace.path("home/config-area/config.yaml"),
            workspace.path("home/target/state"),
        )
        .unwrap();
        let home = canonical_home_directory(&context.home_directory).unwrap();
        let environment = environment(
            Some("base"),
            &["~/profiles", "~/profile-area/profiles"],
            "~/store-area/store",
        );
        let write_profile = |target| {
            workspace.write("home/profiles/base.yaml", &format!(
            r#"
schema_version: 10
id: base
resources:
  tree:
    type: file
    properties: {{ kind: directory, operation: copy, source: {{ store: dotfiles, path: tree }}, target: {target} }}
"#
        ))
        };

        let _forbid_target = crate::test_support::forbid_target_inspection();
        for (target, protected) in [
            ("target", "target/state"),
            ("target/state", "target/state"),
            ("target/state/child", "target/state"),
            ("runtime-area", "runtime-area/runtime"),
            ("config-area", "config-area/config.yaml"),
            ("config-area/config.yaml", "config-area/config.yaml"),
            ("profile-area", "profile-area/profiles/unselected.yaml"),
            ("store-area", "store-area/store"),
        ] {
            write_profile(format!("~/{target}"));
            assert!(
                matches!(
                    directory_copy::resolve_candidate(&context, &environment, None),
                    Err(ResolverError::TargetOverlapsProtectedPath { target_path, protected_path })
                        if target_path.as_path() == home.as_path().join(target)
                            && protected_path.as_path() == home.as_path().join(protected)
                ),
                "expected {target} to overlap {protected}"
            );
        }

        write_profile("~/target-other".to_owned());
        assert!(matches!(
            directory_copy::resolve_candidate(&context, &environment, None),
            Err(ResolverError::StoreVerification { .. })
        ));
    }

    #[test]
    fn directory_copy_candidate_requires_closed_properties_and_schema_eight() {
        let yaml = r#"
schema_version: 8
id: root
resources:
  config:
    type: file
    properties:
      kind: directory
      operation: copy
      source: { store: dotfiles, path: tree }
      target: ~/child
"#;
        let candidate = ProfileGeneration::SchemaEight;
        assert!(ProfileDeclaration::parse_generation(yaml, candidate).is_ok());
        for invalid in [
            yaml.replace("schema_version: 8", "schema_version: 7"),
            yaml.replace("schema_version: 8", "schema_version: '8'"),
            yaml.replace("      target: ~/child", ""),
            yaml.replace("store: dotfiles, ", ""),
            yaml.replace(", path: tree", ""),
            yaml.replace(
                "      target: ~/child",
                "      target: ~/child\n      unrecognized: true",
            ),
        ] {
            assert!(
                ProfileDeclaration::parse_generation(&invalid, candidate).is_err(),
                "{invalid}"
            );
        }
    }

    #[test]
    fn normal_resolution_rejects_unsupported_profile_schemas_before_store_or_target_access() {
        let workspace = TestWorkspace::new();
        let context = workspace.context();
        let environment = environment_without_stores("root", &["../profiles"]);

        for schema_version in [3, 2, 99] {
            workspace.write(
                "profiles/root.yaml",
                &format!(
                    "schema_version: {schema_version}\nid: root\nresources:\n  config:\n    type: file\n    properties:\n      kind: file\n      source: {{ store: missing, path: config }}\n      target: ~/.must-not-be-observed\n      operation: link\n"
                ),
            );

            let _no_targets = crate::test_support::forbid_target_inspection();
            let _no_mutation = crate::test_support::forbid_mutation();
            let error = resolve(&context, &environment, None).unwrap_err();

            assert!(
                matches!(error, ResolverError::InvalidProfileSchema { .. }),
                "schema {schema_version} must stop normal resolution at the schema gate: {error}"
            );
        }
    }

    #[test]
    fn resolver_validates_parameter_binding_type_and_name_matrix_before_store_or_target_access() {
        let workspace = TestWorkspace::new();
        let context = workspace.context();
        let environment = environment_without_stores("root", &["../profiles"]);
        workspace.write(
            "profiles/child.yaml",
            current_profile!("\nid: child\nparameters: { text: string, count: integer, enabled: boolean, values: list }\nresources: {}\n"),
        );

        for (name, include, expected) in [
            (
                "missing binding",
                "id: child\n    as: child\n    with: { text: value, count: 1, enabled: true }",
                "missing binding values",
            ),
            (
                "unknown binding",
                "id: child\n    as: child\n    with: { text: value, count: 1, enabled: true, values: [], extra: value }",
                "unknown binding extra",
            ),
            (
                "wrong scalar type",
                "id: child\n    as: child\n    with: { text: 1, count: 1, enabled: true, values: [] }",
                "invalid binding text",
            ),
            (
                "wrong list type",
                "id: child\n    as: child\n    with: { text: value, count: 1, enabled: true, values: value }",
                "invalid binding values",
            ),
        ] {
            workspace.write(
                "profiles/root.yaml",
                &format!(
                    "schema_version: {CURRENT_MANAGED_GENERATION}\nid: root\nincludes:\n  - {include}\nresources: {{}}\n"
                ),
            );
            let _no_targets = crate::test_support::forbid_target_inspection();
            let _no_mutation = crate::test_support::forbid_mutation();
            let error = resolve(&context, &environment, None).unwrap_err();
            assert!(
                match (expected, error) {
                    (
                        "missing binding values",
                        ResolverError::MissingParameterBinding {
                            defining_profile,
                            instance,
                            parameter,
                        },
                    ) =>
                        defining_profile == "child"
                            && instance == "root/child"
                            && parameter == "values",
                    (
                        "unknown binding extra",
                        ResolverError::UnknownParameterBinding {
                            defining_profile,
                            instance,
                            parameter,
                        },
                    ) =>
                        defining_profile == "child"
                            && instance == "root/child"
                            && parameter == "extra",
                    (
                        "invalid binding text",
                        ResolverError::InvalidParameterBinding {
                            defining_profile,
                            instance,
                            parameter,
                            ..
                        },
                    ) =>
                        defining_profile == "child"
                            && instance == "root/child"
                            && parameter == "text",
                    (
                        "invalid binding values",
                        ResolverError::InvalidParameterBinding {
                            defining_profile,
                            instance,
                            parameter,
                            ..
                        },
                    ) =>
                        defining_profile == "child"
                            && instance == "root/child"
                            && parameter == "values",
                    _ => false,
                },
                "{name} must report its defining profile, instance, and binding: {expected}"
            );
        }
    }

    #[test]
    fn resolver_validates_reference_scope_and_post_binding_property_types_without_target_access() {
        let workspace = TestWorkspace::new();
        let context = workspace.context();
        let environment = environment_without_stores("root", &["../profiles"]);
        workspace.write(
            "profiles/child.yaml",
            current_profile!("\nid: child\nparameters: { value: string }\nresources:\n  config:\n    type: file\n    properties:\n      kind: { parameter: missing }\n      source: { store: dotfiles, path: config }\n      target: { parameter: value }\n      operation: link\n"),
        );
        workspace.write(
            "profiles/root.yaml",
            current_profile!("\nid: root\nincludes:\n  - id: child\n    as: child\n    with: { value: ~/.config }\nresources: {}\n"),
        );
        let _no_targets = crate::test_support::forbid_target_inspection();
        let _no_mutation = crate::test_support::forbid_mutation();
        let error = resolve(&context, &environment, None).unwrap_err();
        assert!(matches!(
            error,
            ResolverError::UndeclaredParameterReference { defining_profile, instance, property, parameter }
                if defining_profile == "child" && instance == "root/child" && property == "kind" && parameter == "missing"
        ));

        workspace.write(
            "profiles/child.yaml",
            current_profile!("\nid: child\nparameters: { value: string }\nresources:\n  config:\n    type: file\n    properties:\n      kind: { parameter: value }\n      source: { store: dotfiles, path: config }\n      target: ~/.config\n      operation: link\n"),
        );
        let error = resolve(&context, &environment, None).unwrap_err();
        assert!(matches!(
            error,
            ResolverError::InvalidPropertyValue { defining_profile, instance, property, reason }
                if defining_profile == "child" && instance == "root/child" && property == "kind" && reason == "must be file or directory"
        ));

        workspace.write(
            "profiles/child.yaml",
            current_profile!("\nid: child\nparameters: { value: string }\nresources:\n  config:\n    type: file\n    properties:\n      kind: [file]\n      source: { store: dotfiles, path: config }\n      target: ~/.config\n      operation: link\n"),
        );
        let error = resolve(&context, &environment, None).unwrap_err();
        assert!(matches!(
            error,
            ResolverError::InvalidPropertyValue { defining_profile, instance, property, reason }
                if defining_profile == "child" && instance == "root/child" && property == "kind" && reason == "must be a string"
        ));
    }

    #[test]
    fn resolver_deduplicates_equal_order_independent_bindings_but_preserves_alias_identity() {
        let workspace = TestWorkspace::new();
        workspace.write("store/config", "content");
        workspace.write(
            "profiles/child.yaml",
            current_profile!("\nid: child\nparameters: { target: string, values: list }\nresources:\n  config:\n    type: file\n    properties:\n      kind: file\n      source: { store: dotfiles, path: config }\n      target: { parameter: target }\n      operation: link\n"),
        );
        workspace.write(
            "profiles/root.yaml",
            current_profile!("\nid: root\nincludes:\n  - id: child\n    as: first\n    with: { target: ~/.first, values: [one, 2, true] }\n  - id: child\n    as: first\n    with: { values: [one, 2, true], target: ~/.first }\n  - id: child\n    as: second\n    with: { target: ~/.second, values: [one, 2, true] }\nresources: {}\n"),
        );

        let resolved = resolve(
            &workspace.context(),
            &environment(Some("root"), &["../profiles"], "../store"),
            None,
        )
        .unwrap();
        assert_eq!(
            resolved
                .resources()
                .iter()
                .map(|resource| resource.resource_id().as_str())
                .collect::<Vec<_>>(),
            ["root/first/config", "root/second/config"]
        );
    }

    #[test]
    fn resolver_rejects_duplicate_profile_ids_with_every_defining_file() {
        let workspace = TestWorkspace::new();
        workspace.write("profiles-a/one.yaml", &profile("base", &[], ""));
        workspace.write("profiles-b/two.yaml", &profile("base", &[], ""));
        let context = workspace.context();
        let environment = environment_without_stores("base", &["../profiles-a", "../profiles-b"]);

        let error = resolve(&context, &environment, None).unwrap_err();

        match error {
            ResolverError::DuplicateProfileId { profile_id, files } => {
                assert_eq!(profile_id.as_str(), "base");
                assert_eq!(files.len(), 2);
            }
            unexpected => panic!("unexpected resolver error: {unexpected:?}"),
        }
    }

    #[test]
    fn resolver_rejects_missing_includes_and_include_cycles() {
        let workspace = TestWorkspace::new();
        workspace.write("missing/base.yaml", &profile("base", &["absent"], ""));
        let context = workspace.context();
        let missing_environment = environment_without_stores("base", &["../missing"]);
        let missing_error = resolve(&context, &missing_environment, None).unwrap_err();
        assert!(matches!(
            missing_error,
            ResolverError::MissingIncludedProfile { .. }
        ));

        workspace.write("cycle/base.yaml", &profile("base", &["workstation"], ""));
        workspace.write(
            "cycle/workstation.yaml",
            &profile("workstation", &["base"], ""),
        );
        let cycle_environment = environment_without_stores("workstation", &["../cycle"]);
        let cycle_error = resolve(&context, &cycle_environment, None).unwrap_err();
        assert!(matches!(cycle_error, ResolverError::IncludeCycle { .. }));
    }

    #[test]
    fn resolver_rejects_duplicate_normalized_targets_after_profile_composition() {
        let workspace = TestWorkspace::new();
        workspace.write("store/git/config", "[user]\n");
        workspace.write(
            "profiles/base.yaml",
            &profile(
                "base",
                &[],
                &file_resource("git", "git/config", "~/.gitconfig"),
            ),
        );
        workspace.write(
            "profiles/workstation.yaml",
            &profile(
                "workstation",
                &["base"],
                &file_resource("git-work", "git/config", "~/.gitconfig"),
            ),
        );
        let context = workspace.context();
        let environment = environment(Some("workstation"), &["../profiles"], "../store");

        let error = resolve(&context, &environment, None).unwrap_err();

        assert!(matches!(
            error,
            ResolverError::InvalidDesired(ResolvedDesiredError::DuplicateTarget { .. })
        ));
    }

    #[test]
    fn resolver_rejects_invalid_source_grammar_and_non_regular_sources_before_target_inspection() {
        let workspace = TestWorkspace::new();
        workspace.create_dir("store/a-directory");
        workspace.write(
            "profiles/workstation.yaml",
            &profile(
                "workstation",
                &[],
                &file_resource("bad-path", "git/../config", "~/.uncreated/target"),
            ),
        );
        let context = workspace.context();
        let environment = environment(Some("workstation"), &["../profiles"], "../store");

        let grammar_error = resolve(&context, &environment, None).unwrap_err();
        assert!(matches!(
            grammar_error,
            ResolverError::InvalidSourcePath { .. }
        ));

        workspace.write(
            "profiles/workstation.yaml",
            &profile(
                "workstation",
                &[],
                &file_resource("directory", "a-directory", "~/.uncreated/target"),
            ),
        );
        let desired = resolve_for_inspection(&context, &environment, None).unwrap();
        assert!(matches!(
            desired.variants(),
            [ResolvedResource::FileLink(_)]
        ));

        let non_regular_error = resolve_for_apply(&context, &environment, None).unwrap_err();
        assert!(matches!(
            non_regular_error,
            ResolverError::SourceVerification {
                source: SourceVerificationError::SourceNotRegular { .. },
                ..
            }
        ));
        assert!(!workspace.path("home/.uncreated").exists());
    }

    #[test]
    fn resolver_source_path_grammar_rejects_each_forbidden_syntax_class() {
        for source_path in [
            "",
            "/absolute",
            "~/home-relative",
            "a//b",
            "a/./b",
            "a/../b",
            "a\\b",
            "C:/windows-prefix",
            "C:config",
        ] {
            assert!(
                matches!(
                    parse_source_path(source_path),
                    Err(ResolverError::InvalidSourcePath { .. })
                ),
                "{source_path:?} must not be a valid source path"
            );
        }
        assert!(parse_source_path("git/config").is_ok());
    }

    #[test]
    fn resolver_rejects_windows_drive_relative_configuration_paths() {
        let workspace = TestWorkspace::new();
        let context = workspace.context();

        let discovery_environment = environment_without_stores("base", &["C:profiles"]);
        let discovery_error = resolve(&context, &discovery_environment, None).unwrap_err();
        assert!(matches!(
            discovery_error,
            ResolverError::InvalidConfigurationPath { value } if value == "C:profiles"
        ));

        workspace.write("profiles/base.yaml", &profile("base", &[], ""));
        let store_environment = environment(Some("base"), &["../profiles"], "C:store");
        let store_error = resolve(&context, &store_environment, None).unwrap_err();
        assert!(matches!(
            store_error,
            ResolverError::InvalidConfigurationPath { value } if value == "C:store"
        ));
    }

    #[test]
    fn resolver_rejects_target_dot_components_before_any_target_observation() {
        let workspace = TestWorkspace::new();
        let context = workspace.context();

        for target_path in ["~/.config/./loadout", "~/.config/../loadout"] {
            assert!(
                matches!(
                    bind_target_path(target_path, &context),
                    Err(ResolverError::InvalidTargetPath { .. })
                ),
                "{target_path:?} must not be a valid target path"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn resolver_rejects_a_symlinked_source_parent() {
        use std::os::unix::fs::symlink;

        let workspace = TestWorkspace::new();
        workspace.write("outside/config", "[user]\n");
        workspace.create_dir("store");
        symlink(workspace.path("outside"), workspace.path("store/linked")).unwrap();
        workspace.write(
            "profiles/workstation.yaml",
            &profile(
                "workstation",
                &[],
                &file_resource("git", "linked/config", "~/.gitconfig"),
            ),
        );
        let context = workspace.context();
        let environment = environment(Some("workstation"), &["../profiles"], "../store");

        let error = resolve_for_apply(&context, &environment, None).unwrap_err();

        assert!(matches!(
            error,
            ResolverError::SourceVerification {
                source: SourceVerificationError::SourceParentLinkOrReparsePoint { .. },
                ..
            }
        ));
    }

    #[cfg(unix)]
    #[test]
    fn resolver_rejects_a_symlinked_source_file() {
        use std::os::unix::fs::symlink;

        let workspace = TestWorkspace::new();
        workspace.write("outside/config", "[user]\n");
        workspace.create_dir("store");
        symlink(
            workspace.path("outside/config"),
            workspace.path("store/config"),
        )
        .unwrap();
        workspace.write(
            "profiles/workstation.yaml",
            &profile(
                "workstation",
                &[],
                &file_resource("git", "config", "~/.gitconfig"),
            ),
        );
        let context = workspace.context();
        let environment = environment(Some("workstation"), &["../profiles"], "../store");

        let error = resolve_for_apply(&context, &environment, None).unwrap_err();

        assert!(matches!(
            error,
            ResolverError::SourceVerification {
                source: SourceVerificationError::SourceLinkOrReparsePoint { .. },
                ..
            }
        ));
    }

    #[test]
    fn resolver_rejects_targets_that_name_control_or_store_paths() {
        let workspace = TestWorkspace::new();
        let _default_context = workspace.context();
        workspace.write("store/git/config", "[user]\n");
        workspace.write(
            "profiles/workstation.yaml",
            &profile(
                "workstation",
                &[],
                &file_resource("git", "git/config", "~/.config/loadout/config.yaml"),
            ),
        );
        workspace.write("home/.config/loadout/loadout.yaml", "schema_version: 1\n");
        let context = ResolverContext::new(
            workspace.path("home"),
            workspace.path("home/.config/loadout/loadout.yaml"),
            workspace.path("config/config.yaml"),
            workspace.path("state"),
        )
        .unwrap();
        let store_environment = environment(Some("workstation"), &["../profiles"], "../store");

        let control_error = resolve(&context, &store_environment, None).unwrap_err();
        assert!(matches!(
            control_error,
            ResolverError::ProtectedTarget {
                protected_by: "runtime configuration directory",
                ..
            }
        ));

        workspace.write("home/store/git/config", "[user]\n");
        let store_target = workspace.path("home/store/git/managed");
        workspace.write(
            "profiles/workstation.yaml",
            &profile(
                "workstation",
                &[],
                &file_resource("git", "git/config", &store_target.to_string_lossy()),
            ),
        );
        let home_store_environment =
            environment(Some("workstation"), &["../profiles"], "../home/store");
        let store_error = resolve(&context, &home_store_environment, None).unwrap_err();
        assert!(matches!(
            store_error,
            ResolverError::ProtectedTarget {
                protected_by: "local store root",
                ..
            }
        ));
    }

    #[cfg(unix)]
    #[test]
    fn resolver_rejects_targets_inside_physical_protected_paths_through_a_home_alias() {
        use std::os::unix::fs::symlink;

        let workspace = TestWorkspace::new();
        workspace.write("physical-home/store/git/config", "[user]\nname = Example\n");
        workspace.write("physical-home/runtime/loadout.yaml", "schema_version: 1\n");
        workspace.write(
            "physical-home/environment/config.yaml",
            "schema_version: 1\n",
        );
        workspace.create_dir("physical-home/state");
        workspace.write(
            "physical-home/profiles/workstation.yaml",
            &profile("workstation", &[], ""),
        );
        symlink(
            workspace.path("physical-home"),
            workspace.path("declared-home"),
        )
        .unwrap();
        let context = ResolverContext::new(
            workspace.path("declared-home"),
            workspace.path("declared-home/runtime/loadout.yaml"),
            workspace.path("declared-home/environment/config.yaml"),
            workspace.path("declared-home/state"),
        )
        .unwrap();
        let environment = environment(Some("workstation"), &["../profiles"], "../store");
        let source_before =
            fs::read_to_string(workspace.path("physical-home/store/git/config")).unwrap();
        let runtime_before =
            fs::read_to_string(workspace.path("physical-home/runtime/loadout.yaml")).unwrap();
        let environment_before =
            fs::read_to_string(workspace.path("physical-home/environment/config.yaml")).unwrap();

        for (target, protected_by) in [
            ("~/store/managed", "local store root"),
            ("~/runtime/managed", "runtime configuration directory"),
            (
                "~/environment/config.yaml",
                "environment configuration file",
            ),
            ("~/state/managed", "state directory"),
        ] {
            workspace.write(
                "physical-home/profiles/workstation.yaml",
                &profile(
                    "workstation",
                    &[],
                    &file_resource("managed", "git/config", target),
                ),
            );

            let error = resolve(&context, &environment, None).unwrap_err();

            match error {
                ResolverError::ProtectedTarget {
                    protected_by: actual,
                    ..
                } => assert_eq!(actual, protected_by),
                unexpected => panic!("unexpected resolver error: {unexpected:?}"),
            }
        }

        assert_eq!(
            fs::read_to_string(workspace.path("physical-home/store/git/config")).unwrap(),
            source_before
        );
        assert_eq!(
            fs::read_to_string(workspace.path("physical-home/runtime/loadout.yaml")).unwrap(),
            runtime_before
        );
        assert_eq!(
            fs::read_to_string(workspace.path("physical-home/environment/config.yaml")).unwrap(),
            environment_before
        );
        assert!(
            !workspace.path("physical-home/store/managed").exists(),
            "resolver must reject a target in the physical local store before any target mutation"
        );
    }

    #[test]
    fn resolver_validates_profile_resource_store_and_root_identifiers() {
        let workspace = TestWorkspace::new();
        workspace.write(
            "profiles/workstation.yaml",
            &profile("Workstation", &[], ""),
        );
        let context = workspace.context();
        let no_store_environment = environment_without_stores("workstation", &["../profiles"]);

        let profile_error = resolve(&context, &no_store_environment, None).unwrap_err();
        assert!(matches!(
            profile_error,
            ResolverError::InvalidIdentifier {
                role: "profile ID",
                ..
            }
        ));

        workspace.write("store/git/config", "[user]\n");
        workspace.write(
            "profiles/workstation.yaml",
            &profile(
                "workstation",
                &[],
                &file_resource("Git", "git/config", "~/.gitconfig"),
            ),
        );
        let store_environment = environment(Some("workstation"), &["../profiles"], "../store");
        let resource_error = resolve(&context, &store_environment, None).unwrap_err();
        assert!(
            matches!(
                resource_error,
                ResolverError::InvalidOrchestrationReference {
                    relation: "resource ID",
                    ..
                }
            ),
            "{resource_error:?}"
        );

        workspace.write(
            "profiles/workstation.yaml",
            &profile(
                "workstation",
                &[],
                &file_resource("git", "git/config", "~/.gitconfig"),
            ),
        );
        let missing_store_error = resolve(&context, &no_store_environment, None).unwrap_err();
        assert!(matches!(
            missing_store_error,
            ResolverError::MissingStore { .. }
        ));

        let absent_default = environment_without_stores("absent", &["../profiles"]);
        let default_error = resolve(&context, &absent_default, None).unwrap_err();
        assert!(matches!(
            default_error,
            ResolverError::RootProfileNotDiscovered { .. }
        ));
    }

    #[test]
    fn resolver_rejects_a_missing_local_store_root() {
        let workspace = TestWorkspace::new();
        workspace.write(
            "profiles/workstation.yaml",
            &profile("workstation", &[], ""),
        );
        let context = workspace.context();
        let environment = environment(Some("workstation"), &["../profiles"], "../missing-store");

        let error = resolve(&context, &environment, None).unwrap_err();

        assert!(matches!(
            error,
            ResolverError::StoreVerification {
                source: SourceVerificationError::StoreRootIo { .. },
                ..
            }
        ));
    }

    #[cfg(unix)]
    #[test]
    fn resolver_does_not_follow_a_symlinked_profile_file_during_discovery() {
        use std::os::unix::fs::symlink;

        let workspace = TestWorkspace::new();
        workspace.write("outside/workstation.yaml", &profile("workstation", &[], ""));
        workspace.create_dir("profiles");
        symlink(
            workspace.path("outside/workstation.yaml"),
            workspace.path("profiles/workstation.yaml"),
        )
        .unwrap();
        let context = workspace.context();
        let environment = environment_without_stores("workstation", &["../profiles"]);

        let error = resolve(&context, &environment, None).unwrap_err();

        assert!(matches!(
            error,
            ResolverError::RootProfileNotDiscovered { .. }
        ));
    }

    #[cfg(unix)]
    #[test]
    fn resolver_rejects_a_symlinked_profile_discovery_directory() {
        use std::os::unix::fs::symlink;

        let workspace = TestWorkspace::new();
        workspace.write("outside/workstation.yaml", &profile("workstation", &[], ""));
        symlink(workspace.path("outside"), workspace.path("profiles-link")).unwrap();
        let context = workspace.context();
        let environment = environment_without_stores("workstation", &["../profiles-link"]);

        let error = resolve(&context, &environment, None).unwrap_err();

        assert!(matches!(
            error,
            ResolverError::ProfileDiscoveryLinkOrReparsePoint { .. }
        ));
    }
}
