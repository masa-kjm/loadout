//! Recovery claim collection stops before file Source resolution.

use super::{
    DeclarationInputs, EnvironmentConfig, FileEffect, ProfileGeneration, ProtectedPaths,
    ResolvedDesired, ResolvedPath, ResolverContext, ResolverError, bind_declarations,
    discover_profiles_for_generation, resolve_bound_tasks, resolve_home_alias, verify_bound_store,
};
use crate::domain::desired::ResolvedResource;
use crate::domain::directory_copy::KnownDirectoryCopy;
use crate::domain::known::KnownState;
use crate::domain::path_claims::{ClaimContext, FileClaim, FileClaimKind, ProtectedClaim};

pub(crate) struct RecoveryDeclarations {
    pub(crate) claims: Option<ClaimContext>,
    pub(crate) tasks: ResolvedDesired,
}

pub(crate) fn resolve_recovery_declarations(
    context: &ResolverContext,
    environment: &EnvironmentConfig,
    selected_root: Option<&str>,
    generation: ProfileGeneration,
    allow_tasks: bool,
) -> Result<RecoveryDeclarations, ResolverError> {
    let profiles = discover_profiles_for_generation(context, environment, allow_tasks, generation)?;
    let input = bind_declarations(
        context,
        environment,
        selected_root,
        profiles,
        generation,
        true,
    )?;
    let claims = input
        .protected_paths
        .home_bound
        .then(|| input.claim_context(context))
        .transpose()?;
    let tasks = resolve_bound_tasks(context, input.tasks, |id, resource_id| {
        let path = input
            .stores
            .get(id)
            .ok_or_else(|| ResolverError::MissingStore {
                resource_id: resource_id.clone(),
                store_id: id.clone(),
            })?;
        Ok(verify_bound_store(id, path)?.root)
    })?;
    let tasks = ResolvedDesired::new(
        input.root_profile,
        tasks
            .into_iter()
            .map(|task| ResolvedResource::from(task.resource)),
    )
    .map_err(ResolverError::InvalidDesired)?
    .with_orchestration(input.orchestration);
    Ok(RecoveryDeclarations { claims, tasks })
}

impl DeclarationInputs {
    pub(super) fn claim_context(
        &self,
        context: &ResolverContext,
    ) -> Result<ClaimContext, ResolverError> {
        let mut claims = self
            .protected_paths
            .claims(context, &self.declared_profiles);
        for path in self.stores.values() {
            let lexical = ResolvedPath::new(path)
                .ok()
                .map(|path| {
                    resolve_home_alias(&claims.declared_home, &claims.canonical_home, &path)
                })
                .transpose()?;
            claims.protected.insert(ProtectedClaim {
                declared: path.clone(),
                lexical,
                directory: true,
                store: true,
            });
        }
        for file in &self.resources {
            claims.add_file(FileClaim {
                resource_id: file.resource_id.clone(),
                path: file.target_path.clone(),
                kind: if file.effect == FileEffect::DirectoryCopy {
                    FileClaimKind::Tree
                } else {
                    FileClaimKind::Target
                },
            })?;
        }
        Ok(claims)
    }
}

impl ClaimContext {
    pub(crate) fn add_file(&mut self, mut file: FileClaim) -> Result<(), ResolverError> {
        file.path = resolve_home_alias(&self.declared_home, &self.canonical_home, &file.path)?;
        self.files.insert(file);
        Ok(())
    }

    pub(crate) fn add_known(
        &mut self,
        file_known: &KnownState,
        directory_known: &[KnownDirectoryCopy],
    ) -> Result<(), ResolverError> {
        for file in file_known.variants() {
            self.add_file(FileClaim {
                resource_id: file.resource_id().clone(),
                path: file.target_path().clone(),
                kind: FileClaimKind::Target,
            })?;
        }
        for tree in directory_known {
            self.add_file(FileClaim {
                resource_id: tree.resource_id.clone(),
                path: tree.definition.target_path.clone(),
                kind: FileClaimKind::Tree,
            })?;
        }
        Ok(())
    }
}

impl ProtectedPaths {
    pub(super) fn claims(
        &self,
        context: &ResolverContext,
        declared_profiles: &[std::path::PathBuf],
    ) -> ClaimContext {
        let controls = [
            (&context.runtime_config_path, &self.runtime_config_path),
            (
                &context.environment_config_path,
                &self.environment_config_path,
            ),
        ];
        let runtime = context
            .runtime_config_path
            .as_path()
            .parent()
            .expect("protected paths validate runtime configuration parent");
        let protected = controls
            .into_iter()
            .map(|(declared, lexical)| ProtectedClaim {
                declared: declared.as_path().to_owned(),
                lexical: Some(lexical.clone()),
                directory: false,
                store: false,
            })
            .chain(
                self.profile_paths
                    .iter()
                    .zip(declared_profiles)
                    .map(|(path, declared)| ProtectedClaim {
                        declared: declared.clone(),
                        lexical: Some(path.clone()),
                        directory: false,
                        store: false,
                    }),
            )
            .chain([
                ProtectedClaim {
                    declared: runtime.to_owned(),
                    lexical: Some(self.runtime_config_directory.clone()),
                    directory: true,
                    store: false,
                },
                ProtectedClaim {
                    declared: context.state_directory.as_path().to_owned(),
                    lexical: Some(self.state_directory.clone()),
                    directory: true,
                    store: false,
                },
            ])
            .collect();
        ClaimContext {
            declared_home: self.declared_home.clone(),
            canonical_home: self.canonical_home.clone(),
            files: Default::default(),
            protected,
        }
    }
}
