//! Execution of already-planned resource actions.

#[allow(dead_code)]
pub(crate) mod directory_copy;
#[cfg(unix)]
pub(crate) mod directory_link;
#[cfg(windows)]
pub(crate) mod directory_link_windows;
#[cfg(windows)]
pub(crate) use directory_link_windows as directory_link;
pub(crate) mod file_copy;
pub(crate) mod file_link;
pub(crate) mod task;

#[cfg(all(test, any(target_os = "linux", target_os = "macos", windows)))]
mod link_association_tests;

use std::io;
use std::sync::Arc;

use crate::domain::ids::FullyQualifiedResourceId;
use crate::domain::path_claims::{ClaimContext, FileClaim, FileClaimKind};
use crate::domain::paths::ResolvedPath;
use crate::state::operation::RecordedAction;

/// Revalidates fixed Directory Copy claims at an existing file effect's mutation boundary.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct MutationGuard {
    claims: Arc<ClaimContext>,
    resource_id: FullyQualifiedResourceId,
    temporary: Option<ResolvedPath>,
}

impl MutationGuard {
    #[allow(dead_code)]
    pub(crate) fn for_action(claims: &ClaimContext, action: &RecordedAction) -> Self {
        let temporary = action.temporary_path().and_then(|path| {
            crate::resolver::resolve_home_alias(&claims.declared_home, &claims.canonical_home, path)
                .ok()
        });
        Self {
            claims: Arc::new(claims.clone()),
            resource_id: action.resource_id().clone(),
            temporary,
        }
    }

    pub(crate) fn check(&self, path: &ResolvedPath) -> io::Result<()> {
        if !self.claims.files.iter().any(|claim| claim.kind.tree()) {
            return Ok(());
        }
        #[cfg(all(test, any(unix, windows)))]
        crate::test_support::execution_boundary(
            crate::test_support::ExecutionBoundary::BeforeMutationGuardCheck,
        )?;
        let path = crate::resolver::resolve_home_alias(
            &self.claims.declared_home,
            &self.claims.canonical_home,
            path,
        )
        .map_err(|error| io::Error::other(error.to_string()))?;
        let kind = if self.temporary.as_ref() == Some(&path) {
            FileClaimKind::Temporary
        } else {
            FileClaimKind::Target
        };
        let claim = FileClaim {
            resource_id: self.resource_id.clone(),
            path,
            kind,
        };
        self.claims.verify_disjoint(&claim).map_err(|issue| {
            io::Error::other(format!(
                "Directory Copy disjointness check for {} against {}: {:?}",
                issue.file.path.as_path().display(),
                issue.other.display(),
                issue.kind
            ))
        })
    }
}
