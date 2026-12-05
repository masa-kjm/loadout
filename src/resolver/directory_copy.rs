//! Private schema-8 candidate resolution before the managed-generation cutover.

use super::{
    EnvironmentConfig, FileEffect, FileResolutionMode, ProfileGeneration, ProtectedPaths,
    ResolvedDesired, ResolvedPath, ResolverContext, ResolverError, bind_resource_inputs,
    bind_target_below, discover_profiles_for_generation, resolve_file_resource, resolve_home_alias,
};
use crate::domain::desired::ResolvedDesiredError;
use crate::domain::directory_copy::{DirectoryCopyDefinition, ResolvedDirectoryCopy};
use crate::domain::hashes::{CanonicalHashError, DesiredHash, desired_hash_v8};
use crate::domain::ids::FullyQualifiedResourceId;
use crate::inspection::directory_copy::{TreeObservation, observe_source};
use crate::inspection::source::PhysicalStoreRoot;
use std::collections::BTreeMap;

pub(crate) struct DirectoryCopyCandidate {
    pub(crate) existing: ResolvedDesired,
    pub(crate) directory_copies: Vec<ResolvedDirectoryCopy>,
    pub(crate) store_roots: BTreeMap<FullyQualifiedResourceId, PhysicalStoreRoot>,
}

impl DirectoryCopyCandidate {
    pub(crate) fn desired_hash(&self) -> Result<DesiredHash, CanonicalHashError> {
        desired_hash_v8(&self.existing, &self.directory_copies)
    }
}

pub(crate) fn resolve_candidate(
    context: &ResolverContext,
    environment: &EnvironmentConfig,
    selected_root: Option<&str>,
) -> Result<DirectoryCopyCandidate, ResolverError> {
    let generation = ProfileGeneration::DirectoryCopyCandidate;
    let profiles = discover_profiles_for_generation(context, environment, true, generation)?;
    let (root, resources, tasks, orchestration, _, _) =
        bind_resource_inputs(context, environment, selected_root, profiles, generation)?;
    let mut targets = BTreeMap::new();
    for resource in &resources {
        if let Some(first_resource_id) =
            targets.insert(&resource.target_path, &resource.resource_id)
        {
            return Err(ResolverError::InvalidDesired(
                ResolvedDesiredError::DuplicateTarget {
                    target_path: resource.target_path.clone(),
                    first_resource_id: first_resource_id.clone(),
                    duplicate_resource_id: resource.resource_id.clone(),
                },
            ));
        }
    }
    let mut existing = Vec::new();
    let mut directory_copies = Vec::new();
    let mut store_roots = BTreeMap::new();
    for resource in resources {
        if resource.effect != FileEffect::DirectoryCopy {
            existing.push(resolve_file_resource(resource, FileResolutionMode::Desired)?.0);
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
    existing.extend(tasks.into_iter().map(|task| task.resource.into()));
    let existing = ResolvedDesired::new(root, existing)
        .map_err(ResolverError::InvalidDesired)?
        .with_orchestration(orchestration);
    Ok(DirectoryCopyCandidate {
        existing,
        directory_copies,
        store_roots,
    })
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
