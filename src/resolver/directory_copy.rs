//! Private schema-8 candidate resolution before the managed-generation cutover.

use super::{
    EnvironmentConfig, FileEffect, FileResolutionMode, ProfileGeneration, ProtectedPaths,
    ResolvedApplyInput, ResolvedPath, ResolvedResourceInputs, ResolverContext, ResolverError,
    TaskResolution, bind_declarations, bind_target_below, build_apply_input,
    discover_profiles_for_generation, resolve_bound_inputs, resolve_file_resource,
    resolve_home_alias,
};
use crate::domain::desired::ResolvedDesiredError;
use crate::domain::directory_copy::{DirectoryCopyDefinition, ResolvedDirectoryCopy};
use crate::domain::hashes::{CanonicalHashError, DesiredHash, desired_hash_v8};
use crate::domain::ids::FullyQualifiedResourceId;
use crate::domain::path_claims::ClaimContext;
use crate::inspection::directory_copy::{TreeObservation, observe_source};
use crate::inspection::source::PhysicalStoreRoot;
use std::collections::{BTreeMap, BTreeSet};

#[derive(PartialEq, Eq)]
pub(crate) struct DirectoryCopyCandidate {
    pub(crate) existing: ResolvedApplyInput,
    pub(crate) claims: ClaimContext,
    pub(crate) directory_copies: Vec<ResolvedDirectoryCopy>,
    pub(crate) store_roots: BTreeMap<FullyQualifiedResourceId, PhysicalStoreRoot>,
}

impl DirectoryCopyCandidate {
    pub(crate) fn desired_hash(&self) -> Result<DesiredHash, CanonicalHashError> {
        desired_hash_v8(self.existing.desired(), &self.directory_copies)
    }
}

pub(crate) fn resolve_candidate(
    context: &ResolverContext,
    environment: &EnvironmentConfig,
    selected_root: Option<&str>,
) -> Result<DirectoryCopyCandidate, ResolverError> {
    resolve(
        context,
        environment,
        selected_root,
        true,
        FileResolutionMode::Desired,
        false,
    )
}

pub(crate) fn resolve_candidate_for_apply(
    context: &ResolverContext,
    environment: &EnvironmentConfig,
    selected_root: Option<&str>,
    allow_tasks: bool,
) -> Result<DirectoryCopyCandidate, ResolverError> {
    resolve(
        context,
        environment,
        selected_root,
        allow_tasks,
        FileResolutionMode::Apply,
        false,
    )
}

pub(crate) fn resolve_candidate_for_plan(
    context: &ResolverContext,
    environment: &EnvironmentConfig,
    selected_root: Option<&str>,
    task_history: bool,
) -> Result<DirectoryCopyCandidate, ResolverError> {
    resolve(
        context,
        environment,
        selected_root,
        true,
        if task_history {
            FileResolutionMode::Apply
        } else {
            FileResolutionMode::Desired
        },
        true,
    )
}

pub(crate) fn validate_candidate_profile_schemas(
    context: &ResolverContext,
    environment: &EnvironmentConfig,
    allow_tasks: bool,
) -> Result<(), ResolverError> {
    discover_profiles_for_generation(
        context,
        environment,
        allow_tasks,
        ProfileGeneration::Current,
    )
    .map(|_| ())
}

fn resolve(
    context: &ResolverContext,
    environment: &EnvironmentConfig,
    selected_root: Option<&str>,
    allow_tasks: bool,
    mode: FileResolutionMode,
    verify_links_for_tasks: bool,
) -> Result<DirectoryCopyCandidate, ResolverError> {
    let (inputs, claims) = bind_candidate(context, environment, selected_root, allow_tasks)?;
    let (_, _, tasks, ..) = &inputs;
    let mode = if verify_links_for_tasks && !tasks.is_empty() {
        FileResolutionMode::Apply
    } else {
        mode
    };
    materialize_candidate(inputs, claims, mode)
}

pub(crate) struct BoundUpdateInputs {
    inputs: ResolvedResourceInputs,
    claims: ClaimContext,
}

pub(crate) fn bind_update_inputs(
    context: &ResolverContext,
    environment: &EnvironmentConfig,
) -> Result<BoundUpdateInputs, ResolverError> {
    let (inputs, claims) = bind_candidate(context, environment, None, true)?;
    Ok(BoundUpdateInputs { inputs, claims })
}

impl BoundUpdateInputs {
    pub(crate) fn candidate_ids(&self) -> impl Iterator<Item = &FullyQualifiedResourceId> {
        let (_, _, tasks, ..) = &self.inputs;
        tasks
            .iter()
            .filter(|task| task.update.is_some())
            .map(|task| task.resource.resource_id())
    }

    pub(crate) fn orchestration(&self) -> &crate::domain::desired::ResolvedOrchestration {
        let (_, _, _, orchestration, ..) = &self.inputs;
        orchestration
    }

    pub(crate) fn desired_hash(&self) -> Result<DesiredHash, CanonicalHashError> {
        let (_, files, tasks, ..) = &self.inputs;
        crate::domain::hashes::desired_hash_from_bound_files(
            tasks.iter().map(|task| &task.resource),
            files.iter().map(|file| {
                (
                    &file.resource_id,
                    file.effect,
                    &file.source_path,
                    &file.target_path,
                )
            }),
        )
    }

    pub(crate) fn resolve_required_files(
        mut self,
        required: &BTreeSet<FullyQualifiedResourceId>,
    ) -> Result<DirectoryCopyCandidate, ResolverError> {
        let (_, files, ..) = &mut self.inputs;
        files.retain(|file| required.contains(&file.resource_id));
        materialize_candidate(self.inputs, self.claims, FileResolutionMode::Apply)
    }
}

fn bind_candidate(
    context: &ResolverContext,
    environment: &EnvironmentConfig,
    selected_root: Option<&str>,
    allow_tasks: bool,
) -> Result<(ResolvedResourceInputs, ClaimContext), ResolverError> {
    let generation = ProfileGeneration::Current;
    let profiles = discover_profiles_for_generation(context, environment, allow_tasks, generation)?;
    let declarations = bind_declarations(
        context,
        environment,
        selected_root,
        profiles,
        generation,
        false,
    )?;
    let claims = declarations.claim_context(context)?;
    validate_target_claims(&claims)?;
    let inputs = resolve_bound_inputs(
        context,
        declarations,
        super::StoreInventory::ReferencedForDirectoryCopy,
        TaskResolution::Runtime,
    )?;
    Ok((inputs, claims))
}

fn materialize_candidate(
    (root, resources, tasks, orchestration, checked_instances, exclusions): ResolvedResourceInputs,
    claims: ClaimContext,
    mode: FileResolutionMode,
) -> Result<DirectoryCopyCandidate, ResolverError> {
    let mut existing = Vec::new();
    let mut directory_copies = Vec::new();
    let mut store_roots = BTreeMap::new();
    for resource in resources {
        if resource.effect != FileEffect::DirectoryCopy {
            existing.push(resource);
            continue;
        }
        let definition = DirectoryCopyDefinition::new(resource.source_path, resource.target_path)
            .map_err(ResolverError::InvalidDirectoryCopyDefinition)?;
        let observation = observe_source(&resource.store_root, &definition.source_path);
        let TreeObservation::Complete(complete) = observation else {
            return Err(ResolverError::DirectoryCopySource {
                path: definition.source_path,
                source: Box::new(observation),
            });
        };
        store_roots.insert(resource.resource_id.clone(), resource.store_root);
        directory_copies.push(ResolvedDirectoryCopy {
            resource_id: resource.resource_id,
            definition,
            source_tree: complete.manifest,
        });
    }
    directory_copies.sort_by(|left, right| left.resource_id.cmp(&right.resource_id));
    let mut existing = build_apply_input(
        root,
        existing
            .into_iter()
            .map(|resource| resolve_file_resource(resource, mode)),
        tasks,
        orchestration,
        checked_instances,
        exclusions,
    )?;
    existing.extend_task_artifact_exclusions(claims.files.iter().map(|file| file.path.clone()));
    Ok(DirectoryCopyCandidate {
        existing,
        claims,
        directory_copies,
        store_roots,
    })
}

pub(super) fn validate_target_claims(claims: &ClaimContext) -> Result<(), ResolverError> {
    let mut targets = BTreeMap::new();
    for claim in &claims.files {
        if let Some(first) = targets.insert(&claim.path, &claim.resource_id) {
            return Err(ResolverError::InvalidDesired(
                ResolvedDesiredError::DuplicateTarget {
                    target_path: claim.path.clone(),
                    first_resource_id: first.clone(),
                    duplicate_resource_id: claim.resource_id.clone(),
                },
            ));
        }
    }
    for tree in claims.files.iter().filter(|claim| claim.kind.tree()) {
        if let Some(other) = claims
            .files
            .iter()
            .find(|other| *other != tree && tree.overlaps(other))
        {
            return Err(ResolverError::InvalidDesired(
                ResolvedDesiredError::OverlappingTargets {
                    first_target: tree.path.clone(),
                    first_resource_id: tree.resource_id.clone(),
                    second_target: other.path.clone(),
                    second_resource_id: other.resource_id.clone(),
                },
            ));
        }
        if let Some(protected_path) = claims
            .protected
            .iter()
            .find_map(|claim| claim.lexical_overlap(&tree.path))
        {
            return Err(ResolverError::TargetOverlapsProtectedPath {
                target_path: tree.path.clone(),
                protected_path: protected_path.clone(),
            });
        }
    }
    Ok(())
}

pub(super) fn bind_target(
    raw: &str,
    paths: &ProtectedPaths,
) -> Result<ResolvedPath, ResolverError> {
    let canonical = &paths.canonical_home;
    let target = match bind_target_below(raw, canonical) {
        Err(ResolverError::TargetOutsideHome { .. }) => {
            let declared = bind_target_below(raw, &paths.declared_home)?;
            resolve_home_alias(&paths.declared_home, canonical, &declared)?
        }
        result => result?,
    };
    if target == *canonical {
        return Err(ResolverError::InvalidTargetPath {
            value: raw.to_owned(),
        });
    }
    Ok(target)
}
