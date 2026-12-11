//! Fixed path claims used for recovery and for a freshly planned operation.

use std::collections::BTreeSet;
use std::path::PathBuf;

use crate::domain::ids::FullyQualifiedResourceId;
use crate::domain::paths::ResolvedPath;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum FileClaimKind {
    Target,
    Tree,
    Temporary,
    TreeTemporary,
}

impl FileClaimKind {
    pub(crate) fn tree(self) -> bool {
        matches!(self, Self::Tree | Self::TreeTemporary)
    }

    pub(crate) fn temporary(self) -> bool {
        matches!(self, Self::Temporary | Self::TreeTemporary)
    }
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct FileClaim {
    pub(crate) resource_id: FullyQualifiedResourceId,
    pub(crate) path: ResolvedPath,
    pub(crate) kind: FileClaimKind,
}

impl FileClaim {
    pub(crate) fn overlaps(&self, other: &Self) -> bool {
        let first = self.path.as_path();
        let second = other.path.as_path();
        first.starts_with(second) || second.starts_with(first)
    }
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct ProtectedClaim {
    pub(crate) declared: PathBuf,
    pub(crate) lexical: Option<ResolvedPath>,
    pub(crate) directory: bool,
    pub(crate) store: bool,
}

impl ProtectedClaim {
    /// A subtree may neither contain a protected file nor overlap a protected directory.
    pub(crate) fn lexical_overlap(&self, target: &ResolvedPath) -> Option<&ResolvedPath> {
        self.lexical.as_ref().filter(|protected| {
            protected.as_path().starts_with(target.as_path())
                || (self.directory && target.as_path().starts_with(protected.as_path()))
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ClaimContext {
    pub(crate) declared_home: ResolvedPath,
    pub(crate) canonical_home: ResolvedPath,
    pub(crate) files: BTreeSet<FileClaim>,
    pub(crate) protected: BTreeSet<ProtectedClaim>,
}
