//! Directory Copy definitions, canonical tree evidence, and shared operation facts.

use std::collections::BTreeSet;
use std::fmt;

use serde::Serialize;

use super::file_copy::{ContentFingerprint, ContentFingerprintError};
use super::hashes::{CanonicalHashError, DefinitionHash, canonical_json, sha256};
use super::ids::FullyQualifiedResourceId;
use super::paths::{ResolvedPath, is_native_tree_component};

const TREE_FORMAT: &str = "loadout.directory-tree.v1";

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct DirectoryCopyDefinition {
    pub(crate) source_path: ResolvedPath,
    pub(crate) target_path: ResolvedPath,
}

impl DirectoryCopyDefinition {
    pub(crate) fn new(
        source_path: ResolvedPath,
        target_path: ResolvedPath,
    ) -> Result<Self, CanonicalHashError> {
        Self::validate_paths(&source_path, &target_path)?;
        Ok(Self {
            source_path,
            target_path,
        })
    }

    pub(super) fn validate_paths(
        source: &ResolvedPath,
        target: &ResolvedPath,
    ) -> Result<(), CanonicalHashError> {
        for path in [source, target] {
            if path.as_path().to_str().is_none() {
                return Err(CanonicalHashError::NonUnicodePath {
                    path: path.as_path().to_owned(),
                });
            }
            if path.as_path().components().any(|component| {
                matches!(component, std::path::Component::Normal(name)
                    if !name.to_str().is_some_and(is_native_tree_component))
            }) {
                return Err(CanonicalHashError::InvalidNativeComponent {
                    path: path.as_path().to_owned(),
                });
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ResolvedDirectoryCopy {
    pub(crate) resource_id: FullyQualifiedResourceId,
    pub(crate) definition: DirectoryCopyDefinition,
    pub(crate) source_tree: TreeManifest,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct KnownDirectoryCopy {
    pub(crate) resource_id: FullyQualifiedResourceId,
    pub(crate) definition_hash: DefinitionHash,
    pub(crate) definition: DirectoryCopyDefinition,
    pub(crate) applied_tree: TreeManifest,
}

/// Facts shared by the planner and state validation, independent of their wire representation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum DirectoryCopyAction {
    Create {
        old: Option<KnownDirectoryCopy>,
        final_effect: KnownDirectoryCopy,
    },
    Replace {
        old: KnownDirectoryCopy,
        final_effect: KnownDirectoryCopy,
    },
    Remove(KnownDirectoryCopy),
    ForgetMissing(KnownDirectoryCopy),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum DirectoryCopyPredicate {
    Missing(ResolvedPath),
    ExpectedTree {
        target_path: ResolvedPath,
        fingerprint: TreeFingerprint,
    },
}

/// The planner sees a complete digest or a typed obstruction without filesystem handles.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum DirectoryCopyTarget {
    Missing,
    Complete(TreeFingerprint),
    NonDirectory,
    Unsafe {
        path: std::path::PathBuf,
    },
    UnsafeParent {
        path: std::path::PathBuf,
        safety: super::actual::ParentSafety,
    },
    Unavailable {
        path: std::path::PathBuf,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct DirectoryCopyTemporary {
    pub(crate) path: ResolvedPath,
    pub(crate) fingerprint: TreeFingerprint,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct TreeFingerprint(ContentFingerprint);

impl TreeFingerprint {
    pub(crate) fn parse(value: impl Into<String>) -> Result<Self, ContentFingerprintError> {
        ContentFingerprint::parse(value).map(Self)
    }

    pub(crate) fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum TreeEntryKind {
    Directory,
    File(ContentFingerprint),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct TreeEntry {
    pub(crate) path: Vec<String>,
    pub(crate) kind: TreeEntryKind,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct TreeManifest {
    entries: Vec<TreeEntry>,
    fingerprint: TreeFingerprint,
}

impl TreeManifest {
    pub(crate) fn from_observed_entries(
        mut entries: Vec<TreeEntry>,
    ) -> Result<Self, ManifestError> {
        entries.sort_by(|left, right| left.path.cmp(&right.path));
        Self::from_canonical_entries(entries)
    }

    /// Validates recorded order instead of repairing it before comparing the recorded digest.
    pub(crate) fn from_recorded_entries(
        entries: Vec<TreeEntry>,
        fingerprint: &TreeFingerprint,
    ) -> Result<Self, ManifestError> {
        let manifest = Self::from_canonical_entries(entries)?;
        if manifest.fingerprint != *fingerprint {
            return Err(ManifestError::FingerprintMismatch);
        }
        Ok(manifest)
    }

    fn from_canonical_entries(entries: Vec<TreeEntry>) -> Result<Self, ManifestError> {
        if !matches!(
            entries.first(),
            Some(TreeEntry { path, kind: TreeEntryKind::Directory }) if path.is_empty()
        ) {
            return Err(ManifestError::InvalidRoot);
        }
        if entries.windows(2).any(|pair| pair[0].path >= pair[1].path) {
            return Err(ManifestError::InvalidOrder);
        }

        let mut directories = BTreeSet::<&[String]>::new();
        directories.insert(&[]);
        for entry in &entries[1..] {
            if !entry.path.iter().all(|name| is_native_tree_component(name)) {
                return Err(ManifestError::InvalidComponent(entry.path.clone()));
            }
            let (_, parent) = entry.path.split_last().expect("non-root canonical path");
            if !directories.contains(parent) {
                return Err(ManifestError::MissingDirectoryParent(entry.path.clone()));
            }
            if entry.kind == TreeEntryKind::Directory {
                directories.insert(&entry.path);
            }
        }

        let canonical = CanonicalTree {
            format: TREE_FORMAT,
            entries: entries.iter().map(CanonicalTreeEntry::from).collect(),
        };
        let fingerprint = TreeFingerprint::parse(sha256(&canonical_json(&canonical)))
            .expect("generated tree digest has canonical SHA-256 spelling");
        Ok(Self {
            entries,
            fingerprint,
        })
    }

    pub(crate) fn entries(&self) -> &[TreeEntry] {
        &self.entries
    }

    pub(crate) fn fingerprint(&self) -> &TreeFingerprint {
        &self.fingerprint
    }
}

#[derive(Serialize)]
struct CanonicalTree<'a> {
    format: &'static str,
    entries: Vec<CanonicalTreeEntry<'a>>,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum CanonicalTreeEntry<'a> {
    Directory {
        path: &'a [String],
    },
    File {
        path: &'a [String],
        content_fingerprint: &'a str,
    },
}

impl<'a> From<&'a TreeEntry> for CanonicalTreeEntry<'a> {
    fn from(entry: &'a TreeEntry) -> Self {
        match &entry.kind {
            TreeEntryKind::Directory => Self::Directory { path: &entry.path },
            TreeEntryKind::File(fingerprint) => Self::File {
                path: &entry.path,
                content_fingerprint: fingerprint.as_str(),
            },
        }
    }
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) enum ManifestError {
    InvalidRoot,
    InvalidOrder,
    InvalidComponent(Vec<String>),
    MissingDirectoryParent(Vec<String>),
    FingerprintMismatch,
}

impl fmt::Display for ManifestError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidRoot => formatter.write_str("tree must start with one directory root"),
            Self::InvalidOrder => {
                formatter.write_str("tree paths must be unique and in canonical order")
            }
            Self::InvalidComponent(path) => {
                write!(formatter, "invalid native tree component in {path:?}")
            }
            Self::MissingDirectoryParent(path) => {
                write!(formatter, "tree entry {path:?} has no directory parent")
            }
            Self::FingerprintMismatch => {
                formatter.write_str("tree fingerprint does not match the manifest")
            }
        }
    }
}

impl std::error::Error for ManifestError {}

impl KnownDirectoryCopy {
    pub(crate) fn expected_tree(&self) -> DirectoryCopyPredicate {
        DirectoryCopyPredicate::ExpectedTree {
            target_path: self.definition.target_path.clone(),
            fingerprint: self.applied_tree.fingerprint().clone(),
        }
    }
}

impl DirectoryCopyTemporary {
    pub(crate) fn expected_tree(&self) -> DirectoryCopyPredicate {
        DirectoryCopyPredicate::ExpectedTree {
            target_path: self.path.clone(),
            fingerprint: self.fingerprint.clone(),
        }
    }

    pub(crate) fn absent(&self) -> DirectoryCopyPredicate {
        DirectoryCopyPredicate::Missing(self.path.clone())
    }
}

impl DirectoryCopyAction {
    pub(crate) fn precondition(&self) -> DirectoryCopyPredicate {
        match self {
            Self::Create { final_effect, .. } | Self::ForgetMissing(final_effect) => {
                DirectoryCopyPredicate::Missing(final_effect.definition.target_path.clone())
            }
            Self::Replace { old, .. } | Self::Remove(old) => old.expected_tree(),
        }
    }

    pub(crate) fn target_postcondition(&self) -> DirectoryCopyPredicate {
        match self {
            Self::Create { final_effect, .. } | Self::Replace { final_effect, .. } => {
                final_effect.expected_tree()
            }
            Self::Remove(old) | Self::ForgetMissing(old) => {
                DirectoryCopyPredicate::Missing(old.definition.target_path.clone())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn directory(path: &[&str]) -> TreeEntry {
        TreeEntry {
            path: path.iter().map(|name| (*name).to_owned()).collect(),
            kind: TreeEntryKind::Directory,
        }
    }

    #[test]
    fn manifest_requires_a_root_unique_sorted_paths_and_directory_parents() {
        let root = directory(&[]);
        let child = directory(&["a"]);
        let grandchild = directory(&["a", "b"]);
        let digest = TreeManifest::from_observed_entries(vec![root.clone(), child.clone()])
            .unwrap()
            .fingerprint()
            .clone();
        assert_eq!(
            TreeManifest::from_recorded_entries(vec![], &digest),
            Err(ManifestError::InvalidRoot)
        );
        assert_eq!(
            TreeManifest::from_recorded_entries(
                vec![root.clone(), child.clone(), child.clone()],
                &digest
            ),
            Err(ManifestError::InvalidOrder)
        );
        assert_eq!(
            TreeManifest::from_recorded_entries(
                vec![root.clone(), grandchild.clone(), child.clone()],
                &digest
            ),
            Err(ManifestError::InvalidOrder)
        );
        assert!(matches!(
            TreeManifest::from_recorded_entries(vec![root.clone(), grandchild], &digest),
            Err(ManifestError::MissingDirectoryParent(_))
        ));
        assert!(matches!(
            TreeManifest::from_recorded_entries(vec![root.clone(), directory(&["a/b"])], &digest),
            Err(ManifestError::InvalidComponent(_))
        ));
        assert_eq!(
            TreeManifest::from_recorded_entries(vec![root], &digest),
            Err(ManifestError::FingerprintMismatch)
        );
        assert!(TreeManifest::from_recorded_entries(vec![directory(&[]), child], &digest).is_ok());
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn recorded_manifest_checks_native_component_length_even_with_matching_digest() {
        #[cfg(target_os = "linux")]
        let (valid, invalid) = (format!("{}x", "é".repeat(127)), "a".repeat(256));
        #[cfg(windows)]
        let (valid, invalid) = (format!("{}x", "😀".repeat(127)), "😀".repeat(128));
        #[cfg(target_os = "macos")]
        let (valid, invalid) = ("é".repeat(128), "a".repeat(1024));

        let entries = vec![directory(&[]), directory(&[&invalid])];
        let canonical = CanonicalTree {
            format: TREE_FORMAT,
            entries: entries.iter().map(CanonicalTreeEntry::from).collect(),
        };
        let matching_digest = TreeFingerprint::parse(sha256(&canonical_json(&canonical))).unwrap();
        assert_eq!(
            TreeManifest::from_recorded_entries(entries, &matching_digest),
            Err(ManifestError::InvalidComponent(vec![invalid]))
        );

        let entries = vec![directory(&[]), directory(&[&valid])];
        let observed = TreeManifest::from_observed_entries(entries.clone()).unwrap();
        let fingerprint = observed.fingerprint().clone();
        assert_eq!(
            TreeManifest::from_recorded_entries(entries, &fingerprint),
            Ok(observed)
        );
    }

    #[test]
    fn exact_names_are_sorted_by_components_and_contribute_to_the_digest() {
        let manifest = TreeManifest::from_observed_entries(vec![
            directory(&["a!", "b"]),
            directory(&["a", "b"]),
            directory(&["a!"]),
            directory(&[]),
            directory(&["a"]),
            directory(&["É"]),
            directory(&["E\u{301}"]),
        ])
        .unwrap();
        let observed = manifest
            .entries()
            .iter()
            .map(|entry| entry.path.iter().map(String::as_str).collect::<Vec<_>>())
            .collect::<Vec<_>>();
        assert_eq!(
            observed,
            [
                vec![],
                vec!["E\u{301}"],
                vec!["a"],
                vec!["a", "b"],
                vec!["a!"],
                vec!["a!", "b"],
                vec!["É"]
            ]
        );
        assert_eq!(
            manifest.fingerprint().as_str(),
            "sha256:51841e9d6ac99cca9d3ac6aadec9222399319fcfa7e9fbdec5896307283e4c10"
        );
        let empty = TreeManifest::from_observed_entries(vec![directory(&[])]).unwrap();
        assert_eq!(
            empty.fingerprint().as_str(),
            "sha256:ddc88f977de16bc359f8d9278a544c86e1edae224d36628b077cc316112125fe"
        );
        assert_ne!(manifest.fingerprint(), empty.fingerprint());
    }
}

#[cfg(test)]
mod definition_tests {
    use super::*;
    use crate::domain::desired::ResolvedDesired;
    use crate::domain::hashes::{desired_hash, desired_hash_v8, directory_copy_definition_hash};
    use crate::domain::ids::ProfileId;

    #[test]
    fn directory_copy_definition_and_v8_desired_match_exact_jcs_digests() {
        #[cfg(unix)]
        let (source, target, definition_digest, desired_digest) = (
            "/store/editor",
            "/home/example/editor",
            "sha256:c47aa6a473fdbb07e3a412dcd71bf3531b37135eba22265d237cddfa97bbab98",
            "sha256:5e3ccd3d0be227c7f284f6a7deac0d4d5abae3c0d5fb68a9632f7758994efdab",
        );
        #[cfg(windows)]
        let (source, target, definition_digest, desired_digest) = (
            r"C:\store\editor",
            r"C:\home\example\editor",
            "sha256:b974ef4aef1f8530ca506cc045d4ae42313d4dfb766b8748802870e98666e3dc",
            "sha256:2bd201a922ddcc86482131ae5beccc66c8618a641103dcde329d5f2731edbbf0",
        );
        let definition = DirectoryCopyDefinition::new(
            ResolvedPath::new(source).unwrap(),
            ResolvedPath::new(target).unwrap(),
        )
        .unwrap();
        let desired = ResolvedDesired::new(
            ProfileId::parse("root").unwrap(),
            Vec::<crate::domain::desired::ResolvedResource>::new(),
        )
        .unwrap();
        let resource = ResolvedDirectoryCopy {
            resource_id: FullyQualifiedResourceId::parse("root/editor").unwrap(),
            definition: definition.clone(),
            source_tree: TreeManifest::from_observed_entries(vec![TreeEntry {
                path: Vec::new(),
                kind: TreeEntryKind::Directory,
            }])
            .unwrap(),
        };
        assert_eq!(
            directory_copy_definition_hash(&definition)
                .unwrap()
                .as_str(),
            definition_digest
        );
        assert_eq!(
            desired_hash_v8(&desired, &[resource]).unwrap().as_str(),
            desired_digest
        );
        assert_ne!(
            desired_hash_v8(&desired, &[]).unwrap(),
            desired_hash(&desired).unwrap()
        );
    }
}
