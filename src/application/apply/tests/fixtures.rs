use super::super::ApplyCoordinator;
use crate::declaration::environment_config::EnvironmentConfig;
use crate::domain::desired::ResolvedDesired;
use crate::domain::file_link::ResolvedFileLink;
use crate::domain::ids::{FullyQualifiedResourceId, ProfileId};
use crate::domain::paths::{ResolvedPath, SourceRelativePath};
use crate::inspection::source::{VerifiedSource, resolve_store_root, verify_regular_source};
use crate::resolver::{ResolvedApplyInput, ResolverContext, resolve_for_apply};
use crate::schema_generation::current_profile;
use crate::state::repository::StateRepository;
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static NEXT_WORKSPACE_ID: AtomicU64 = AtomicU64::new(0);

pub(super) struct TestWorkspace {
    root: PathBuf,
}

impl TestWorkspace {
    pub(super) fn new() -> Self {
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let unique_id = NEXT_WORKSPACE_ID.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "loadout-apply-coordinator-test-{}-{timestamp}-{unique_id}",
            std::process::id()
        ));
        fs::create_dir(&root).unwrap();
        fs::create_dir(root.join("home")).unwrap();
        fs::create_dir(root.join("store")).unwrap();
        let root = ResolvedPath::from_platform_canonicalized(fs::canonicalize(root).unwrap())
            .unwrap()
            .into_path_buf();
        Self { root }
    }

    pub(super) fn path(&self, relative: &str) -> PathBuf {
        self.root.join(relative)
    }

    pub(super) fn write(&self, relative: &str, contents: &str) {
        let path = self.path(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    pub(super) fn coordinator(&self) -> ApplyCoordinator {
        ApplyCoordinator::new(
            ResolvedPath::new(self.path("home")).unwrap(),
            ResolvedPath::new(self.path("state")).unwrap(),
        )
    }

    pub(super) fn snapshot(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        fn visit(path: &std::path::Path, snapshot: &mut BTreeMap<PathBuf, Vec<u8>>) {
            let metadata = fs::symlink_metadata(path).unwrap();
            if metadata.file_type().is_symlink() {
                snapshot.insert(
                    path.to_owned(),
                    format!("link:{:?}", fs::read_link(path).unwrap()).into_bytes(),
                );
            } else if metadata.is_dir() {
                snapshot.insert(path.to_owned(), b"directory".to_vec());
                for entry in fs::read_dir(path).unwrap() {
                    visit(&entry.unwrap().path(), snapshot);
                }
            } else {
                snapshot.insert(path.to_owned(), fs::read(path).unwrap());
            }
        }
        let mut snapshot = BTreeMap::new();
        visit(&self.root, &mut snapshot);
        snapshot
    }

    pub(super) fn target_and_state_snapshot(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        let home = self.path("home");
        let state = self.path("state");
        self.snapshot()
            .into_iter()
            .filter(|(path, _)| path.starts_with(&home) || path.starts_with(&state))
            .collect()
    }

    pub(super) fn request(
        &self,
        resources: &[(&str, &str)],
    ) -> crate::application::queries::DeclarationRequest {
        self.write("config/environment.yaml", "schema_version: 2\ndefault_profile: base\nprofile_discovery:\n  paths: [../profiles]\nstores:\n  dotfiles:\n    type: local\n    properties:\n      path: ../store\n");
        let mut profile = String::from(current_profile!("\nid: base\nresources:"));
        if resources.is_empty() {
            profile.push_str(" {}\n");
        } else {
            profile.push('\n');
        }
        for (id, target) in resources {
            profile.push_str(&format!("  {id}:\n    type: file\n    properties:\n      kind: file\n      operation: link\n      source:\n        store: dotfiles\n        path: git/config\n      target: ~/{target}\n"));
        }
        self.write("profiles/base.yaml", &profile);
        crate::application::queries::DeclarationRequest {
            context: ResolverContext::new(
                self.path("home"),
                self.path("config/loadout.yaml"),
                self.path("config/environment.yaml"),
                self.path("state"),
            )
            .unwrap(),
            root: None,
        }
    }

    pub(super) fn repository(&self) -> StateRepository {
        StateRepository::new(ResolvedPath::new(self.path("state")).unwrap())
    }

    fn desired(&self) -> ResolvedDesired {
        ResolvedDesired::new(
            ProfileId::parse("workstation").unwrap(),
            [ResolvedFileLink::new(
                FullyQualifiedResourceId::parse("base/git-config").unwrap(),
                self.verified_source().path().clone(),
                ResolvedPath::new(self.path("home/.gitconfig")).unwrap(),
            )
            .unwrap()],
        )
        .unwrap()
    }

    pub(super) fn verified_source(&self) -> VerifiedSource {
        let root = resolve_store_root(&self.path("store")).unwrap();
        verify_regular_source(&root, &SourceRelativePath::parse("git/config").unwrap()).unwrap()
    }

    pub(super) fn verified_sources(&self) -> BTreeMap<FullyQualifiedResourceId, VerifiedSource> {
        BTreeMap::from([(
            FullyQualifiedResourceId::parse("base/git-config").unwrap(),
            self.verified_source(),
        )])
    }

    pub(super) fn input(&self) -> ResolvedApplyInput {
        ResolvedApplyInput::new_for_test(self.desired(), self.verified_sources())
    }

    pub(super) fn replacement_input(&self) -> ResolvedApplyInput {
        let root = resolve_store_root(&self.path("store")).unwrap();
        let replacement = verify_regular_source(
            &root,
            &SourceRelativePath::parse("git/replacement").unwrap(),
        )
        .unwrap();
        let resource_id = FullyQualifiedResourceId::parse("base/git-config").unwrap();
        let desired = ResolvedDesired::new(
            ProfileId::parse("workstation").unwrap(),
            [ResolvedFileLink::new(
                resource_id.clone(),
                replacement.path().clone(),
                ResolvedPath::new(self.path("home/.gitconfig")).unwrap(),
            )
            .unwrap()],
        )
        .unwrap();
        ResolvedApplyInput::new_for_test(desired, BTreeMap::from([(resource_id, replacement)]))
    }

    pub(super) fn ownership_input(
        &self,
        resource_id: &str,
        source_relative: &str,
    ) -> ResolvedApplyInput {
        let root = resolve_store_root(&self.path("store")).unwrap();
        let source =
            verify_regular_source(&root, &SourceRelativePath::parse(source_relative).unwrap())
                .unwrap();
        let resource_id = FullyQualifiedResourceId::parse(resource_id).unwrap();
        let desired = ResolvedDesired::new(
            ProfileId::parse("workstation").unwrap(),
            [ResolvedFileLink::new(
                resource_id.clone(),
                source.path().clone(),
                ResolvedPath::new(self.path("home/.gitconfig")).unwrap(),
            )
            .unwrap()],
        )
        .unwrap();
        ResolvedApplyInput::new_for_test(desired, BTreeMap::from([(resource_id, source)]))
    }

    pub(super) fn relocation_input(&self) -> ResolvedApplyInput {
        let resource_id = FullyQualifiedResourceId::parse("base/git-config").unwrap();
        let source = self.verified_source();
        let desired = ResolvedDesired::new(
            ProfileId::parse("workstation").unwrap(),
            [ResolvedFileLink::new(
                resource_id.clone(),
                source.path().clone(),
                ResolvedPath::new(self.path("home/.config/gitconfig")).unwrap(),
            )
            .unwrap()],
        )
        .unwrap();
        ResolvedApplyInput::new_for_test(desired, BTreeMap::from([(resource_id, source)]))
    }

    pub(super) fn stale_input(&self) -> ResolvedApplyInput {
        ResolvedApplyInput::new_for_test(
            ResolvedDesired::new(
                ProfileId::parse("workstation").unwrap(),
                Vec::<ResolvedFileLink>::new(),
            )
            .unwrap(),
            BTreeMap::new(),
        )
    }

    pub(super) fn resolved_input(&self) -> ResolvedApplyInput {
        self.write("config/loadout.yaml", "schema_version: 1\n");
        self.write("config/environment.yaml", "schema_version: 1\n");
        self.write(
            "profiles/workstation.yaml",
            current_profile!("\nid: workstation\nresources:\n  git-config:\n    type: file\n    properties:\n      kind: file\n      source:\n        store: dotfiles\n        path: git/config\n      target: ~/.gitconfig\n      operation: link\n"),
        );
        let context = ResolverContext::new(
            self.path("home"),
            self.path("config/loadout.yaml"),
            self.path("config/environment.yaml"),
            self.path("state"),
        )
        .unwrap();
        let environment = EnvironmentConfig::parse(
            "schema_version: 2\ndefault_profile: workstation\nprofile_discovery:\n  paths:\n    - ../profiles\nstores:\n  dotfiles:\n    type: local\n    properties:\n      path: ../store\n",
        )
        .unwrap();

        resolve_for_apply(&context, &environment, None).unwrap()
    }
}

impl Drop for TestWorkspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}
