//! Candidate apply preparation and planning shared by file-only and mixed-effect apply.

mod execution;
pub(super) use execution::{
    TreeActionError, execute_tree, preflight_tree, recover_tree, reserve_tree_temporaries,
};

use std::collections::BTreeMap;

use crate::domain::actual::ActualState;
use crate::domain::diagnostic::{Diagnostic, DirectoryCopyBlockReason};
use crate::domain::directory_copy::{
    DirectoryCopyAction, DirectoryCopyTarget, DirectoryCopyTemporary, KnownDirectoryCopy,
};
use crate::domain::directory_link::ActualDirectoryLinkState;
use crate::domain::known::KnownState;
use crate::domain::path_claims::{ClaimContext, FileClaim, FileClaimKind};
use crate::domain::plan::{ActionKind, Plan, PlannedDirectoryCopyAction, PlannedResourceAction};
use crate::domain::task::{KnownTask, TaskActualState};
use crate::inspection::directory_copy::{TreeObservation, observe_target};
use crate::inspection::path_claims::{ClaimIssue, ClaimIssueKind};
use crate::resolver::ResolverError;
use crate::resolver::directory_copy::DirectoryCopyCandidate;
use crate::state::directory_copy::{DirectoryCopyRecordError, PersistedDirectoryCopyAction};
use crate::state::operation::RecordedAction;
use crate::state::repository::{StateRepositoryError, build_file_records_for_task};
use crate::state::task_document::{TaskDocumentError, TaskOperationDocument};
use crate::state::task_record::TaskActionRecord;

pub(super) struct RecordedTreePaths<'a> {
    pub(super) action: &'a DirectoryCopyAction,
    pub(super) temporary: Option<&'a DirectoryCopyTemporary>,
}

pub(super) struct RecoverySnapshot<'a> {
    pub(super) known: &'a KnownState,
    pub(super) known_trees: &'a [KnownDirectoryCopy],
    pub(super) recorded: Vec<&'a RecordedAction>,
    pub(super) recorded_trees: Vec<RecordedTreePaths<'a>>,
}

pub(super) struct PreparedRecovery {
    pub(super) claims: Option<ClaimContext>,
    pub(super) tasks: crate::domain::desired::ResolvedDesired,
}

pub(super) fn prepare_recovery(
    request: &super::queries::DeclarationRequest,
    snapshot: RecoverySnapshot<'_>,
    allow_tasks: bool,
) -> Result<PreparedRecovery, super::queries::QueryError> {
    let declarations = super::queries::resolve_recovery_declarations(
        request,
        crate::declaration::profile::ProfileGeneration::DirectoryCopyCandidate,
        allow_tasks,
    )?;
    let claims = declarations
        .claims
        .map(|claims| {
            recovery_claims(
                claims,
                snapshot.known,
                snapshot.known_trees,
                snapshot.recorded,
                snapshot.recorded_trees,
            )
        })
        .transpose()
        .map_err(super::queries::QueryError::Resolution)?;
    Ok(PreparedRecovery {
        claims,
        tasks: declarations.tasks,
    })
}

/// Completes the fixed pre-recovery inventory without observing any managed path.
pub(super) fn recovery_claims<'a>(
    mut claims: ClaimContext,
    known: &KnownState,
    known_trees: &[KnownDirectoryCopy],
    recorded: impl IntoIterator<Item = &'a RecordedAction>,
    recorded_trees: impl IntoIterator<Item = RecordedTreePaths<'a>>,
) -> Result<ClaimContext, ResolverError> {
    claims.add_known(known, known_trees)?;
    for action in recorded {
        for path in action.touched_target_paths() {
            claims.add_file(FileClaim {
                resource_id: action.resource_id().clone(),
                path: path.clone(),
                kind: FileClaimKind::Target,
            })?;
        }
        if let Some(path) = action.temporary_path() {
            claims.add_file(FileClaim {
                resource_id: action.resource_id().clone(),
                path: path.clone(),
                kind: FileClaimKind::Temporary,
            })?;
        }
    }
    for recorded in recorded_trees {
        let (old, final_effect) = match recorded.action {
            DirectoryCopyAction::Create { old, final_effect } => (old.as_ref(), final_effect),
            DirectoryCopyAction::Replace { old, final_effect } => (Some(old), final_effect),
            DirectoryCopyAction::Remove(old) | DirectoryCopyAction::ForgetMissing(old) => {
                (None, old)
            }
        };
        for tree in old.into_iter().chain(std::iter::once(final_effect)) {
            claims.add_file(FileClaim {
                resource_id: tree.resource_id.clone(),
                path: tree.definition.target_path.clone(),
                kind: FileClaimKind::Tree,
            })?;
        }
        if let Some(temporary) = recorded.temporary {
            claims.add_file(FileClaim {
                resource_id: final_effect.resource_id.clone(),
                path: temporary.path.clone(),
                kind: FileClaimKind::TreeTemporary,
            })?;
        }
    }
    Ok(claims)
}

/// Recovery uses the guard only when a recorded action needs temporary cleanup.
#[derive(Clone, Copy)]
pub(super) enum RecoveryCleanup<'a> {
    Legacy,
    Guarded(Option<&'a ClaimContext>),
}

impl RecoveryCleanup<'_> {
    pub(super) fn mutation_guard(
        self,
        action: &RecordedAction,
    ) -> Option<crate::executor::MutationGuard> {
        match self {
            Self::Guarded(Some(claims)) => {
                Some(crate::executor::MutationGuard::for_action(claims, action))
            }
            Self::Legacy | Self::Guarded(None) => None,
        }
    }

    pub(super) fn check(
        self,
        action: &RecordedAction,
        inspector: &crate::inspection::file_link::FileLinkInspector,
    ) -> Result<bool, ClaimIssue> {
        let Self::Guarded(claims) = self else {
            return Ok(true);
        };
        let Some(path) = action.temporary_path() else {
            return Ok(false);
        };
        // Safe recorded absence needs no competing claims and grants no deletion authority.
        let condition = crate::domain::plan::TargetCondition::Missing {
            target_path: path.clone(),
        };
        if super::apply::condition_holds(inspector, &condition).unwrap_or(false) {
            return Ok(false);
        }
        let mut file = FileClaim {
            resource_id: action.resource_id().clone(),
            path: path.clone(),
            kind: FileClaimKind::Temporary,
        };
        if let Some(claims) = claims {
            if !claims.files.iter().any(|claim| claim.kind.tree()) {
                return Ok(true);
            }
            if let Ok(normalized) = crate::resolver::resolve_home_alias(
                &claims.declared_home,
                &claims.canonical_home,
                path,
            ) {
                file.path = normalized;
            }
            return claims.verify_disjoint(&file).map(|()| true);
        }
        Err(ClaimIssue {
            file,
            other: path.as_path().to_owned(),
            kind: ClaimIssueKind::Unavailable,
        })
    }
}

pub(crate) struct CandidatePlan {
    pub(crate) plan: Plan,
    pub(super) claims: ClaimContext,
}

/// Checks managed input generations before acquiring or creating a state lock.
pub(super) fn lock_candidate_apply(
    request: &super::queries::DeclarationRequest,
    allow_tasks: bool,
) -> Result<
    crate::state::task_document::TaskLockedDocument,
    super::task_backend::TaskApplyPreparationError,
> {
    use super::queries::{QueryError, load_environment};
    use super::task_backend::TaskApplyPreparationError;
    use crate::state::task_document::{TaskLockedDocument, TaskStateDocument};

    let environment =
        load_environment(&request.context).map_err(TaskApplyPreparationError::Query)?;
    crate::resolver::directory_copy::validate_candidate_profile_schemas(
        &request.context,
        &environment,
        allow_tasks,
    )
    .map_err(|error| TaskApplyPreparationError::Query(QueryError::Resolution(error)))?;
    let state_directory = request.context.state_directory();
    TaskStateDocument::load_directory_copy(state_directory)
        .map_err(|error| TaskApplyPreparationError::Query(QueryError::TaskState(error)))?;
    TaskLockedDocument::open_directory_copy(state_directory.clone())
        .map_err(TaskApplyPreparationError::Lock)
}

pub(super) fn resolve_fresh_candidate(
    request: &super::queries::DeclarationRequest,
    allow_tasks: bool,
) -> Result<DirectoryCopyCandidate, super::queries::QueryError> {
    let environment = super::queries::load_environment(&request.context)?;
    crate::resolver::directory_copy::resolve_candidate_for_apply(
        &request.context,
        &environment,
        request.root.as_deref(),
        allow_tasks,
    )
    .map_err(super::queries::QueryError::Resolution)
}

/// Builds an execution inventory only after the old operation closes and Desired is resolved again.
pub(super) fn plan_candidate<E: From<ResolverError>>(
    candidate: &DirectoryCopyCandidate,
    known: &KnownState,
    known_trees: &[KnownDirectoryCopy],
    known_tasks: &[KnownTask],
    observe_others: impl FnOnce() -> Result<(ActualState, ActualDirectoryLinkState, TaskActualState), E>,
) -> Result<CandidatePlan, E> {
    let mut claims = candidate.claims.clone();
    claims.add_known(known, known_trees)?;

    let mut diagnostics = claims
        .lexical_issues()
        .into_iter()
        .map(diagnostic)
        .collect::<Vec<_>>();
    let desired = candidate.existing.desired();
    diagnostics.extend(crate::planner::directory_copy::identity_conflicts(
        desired,
        known,
        known_tasks,
        &candidate.directory_copies,
        known_trees,
    ));
    diagnostics.extend(crate::planner::task::validate_task_identities(
        desired,
        known,
        known_tasks,
    ));
    let mut tree_actual = BTreeMap::new();
    if diagnostics.is_empty() {
        for tree in claims
            .files
            .iter()
            .filter(|claim| claim.kind == FileClaimKind::Tree)
        {
            if let Err(issue) = claims.verify_disjoint(tree) {
                // An unsafe Target parent prevents tracing this claim without authorizing a tree read.
                let parent = if issue.kind == ClaimIssueKind::Unavailable
                    && issue.other == tree.path.as_path()
                {
                    crate::inspection::directory_copy::TreePath::open(
                        claims.declared_home.as_path(),
                        &claims.canonical_home,
                        &tree.path,
                    )
                    .err()
                    .and_then(|observation| {
                        crate::inspection::directory_copy::target_parent_safety(
                            &claims.canonical_home,
                            &tree.path,
                            &observation,
                        )
                    })
                } else {
                    None
                };
                diagnostics.push(if let Some((path, safety)) = parent {
                    Diagnostic::DirectoryCopyBlocked {
                        resource_id: tree.resource_id.clone(),
                        target_path: tree.path.clone(),
                        reason: DirectoryCopyBlockReason::UnexpectedTarget(
                            DirectoryCopyTarget::UnsafeParent { path, safety },
                        ),
                    }
                } else {
                    diagnostic(issue)
                });
                continue;
            }
            let observation =
                observe_target(&claims.declared_home, &claims.canonical_home, &tree.path);
            let parent = crate::inspection::directory_copy::target_parent_safety(
                &claims.canonical_home,
                &tree.path,
                &observation,
            );
            let actual = if let Some((path, safety)) = parent {
                DirectoryCopyTarget::UnsafeParent { path, safety }
            } else {
                match observation {
                    TreeObservation::Missing => DirectoryCopyTarget::Missing,
                    TreeObservation::NonDirectory => DirectoryCopyTarget::NonDirectory,
                    TreeObservation::Complete(complete) => {
                        DirectoryCopyTarget::Complete(complete.manifest.fingerprint().clone())
                    }
                    TreeObservation::Unsafe { path, .. } => DirectoryCopyTarget::Unsafe { path },
                    TreeObservation::Unavailable { path, .. } => {
                        DirectoryCopyTarget::Unavailable { path }
                    }
                }
            };
            tree_actual.insert(tree.path.clone(), actual);
        }
    }
    if !diagnostics.is_empty() {
        let plan = Plan::new_with_resource_actions([], diagnostics)
            .expect("blocked plans have no actions");
        return Ok(CandidatePlan { plan, claims });
    }
    let (actual, directory_actual, task_actual) = observe_others()?;
    let plan = crate::planner::plan_with_directory_copies(
        desired,
        known,
        &actual,
        &directory_actual,
        known_tasks,
        &task_actual,
        &candidate.directory_copies,
        known_trees,
        &tree_actual,
    );
    for action in plan.resource_actions() {
        let kind = if matches!(action, PlannedResourceAction::DirectoryCopy(_)) {
            FileClaimKind::Tree
        } else {
            FileClaimKind::Target
        };
        for path in action.touched_targets() {
            claims.add_file(FileClaim {
                resource_id: action.resource_id().clone(),
                path: path.clone(),
                kind,
            })?;
        }
    }
    Ok(CandidatePlan { plan, claims })
}

pub(super) fn observe_existing_files(
    desired: &crate::domain::desired::ResolvedDesired,
    known: &KnownState,
    home: &std::path::Path,
) -> Result<(ActualState, ActualDirectoryLinkState), super::queries::QueryError> {
    use super::queries::QueryError;
    let inspector = crate::inspection::file_link::FileLinkInspector::new(home)
        .map_err(QueryError::Inspection)?;
    let actual = inspector
        .inspect(desired, known)
        .map_err(QueryError::Inspection)?;
    let directories = inspector
        .inspect_directory_links(desired, known)
        .map_err(QueryError::Inspection)?;
    Ok((actual, directories))
}

#[derive(Debug)]
pub(super) enum TemporaryReservationError {
    BlockedPlan,
    Claim(ClaimIssue),
    Resolution(ResolverError),
    TreeRecord(DirectoryCopyRecordError),
    Operation(TaskDocumentError),
    Repository(StateRepositoryError),
}

impl From<ResolverError> for TemporaryReservationError {
    fn from(error: ResolverError) -> Self {
        Self::Resolution(error)
    }
}

impl From<ClaimIssue> for TemporaryReservationError {
    fn from(issue: ClaimIssue) -> Self {
        Self::Claim(issue)
    }
}

impl CandidatePlan {
    /// Seals the operation and its physical preflight inventory using the same recorded paths.
    pub(super) fn prepare_operation(
        self,
        id: String,
        desired_hash: String,
        known_files: &KnownState,
        tasks: BTreeMap<String, TaskActionRecord>,
        mut temporaries: BTreeMap<String, DirectoryCopyTemporary>,
    ) -> Result<(TaskOperationDocument, ClaimContext), TemporaryReservationError> {
        if !self.plan.is_executable() {
            return Err(TemporaryReservationError::BlockedPlan);
        }
        let graph = self
            .plan
            .graph()
            .ok_or(TemporaryReservationError::BlockedPlan)?
            .clone();
        let mut records = BTreeMap::new();
        let mut claims = Vec::new();
        let mut file_actions = Vec::new();
        for planned in self.plan.resource_actions() {
            if planned.kind() == ActionKind::Noop
                || matches!(planned, PlannedResourceAction::Task(_))
            {
                continue;
            }
            let node = graph
                .actions
                .iter()
                .find(|node| &node.resource_id == planned.resource_id())
                .ok_or(TemporaryReservationError::BlockedPlan)?;
            let PlannedResourceAction::DirectoryCopy(tree) = planned else {
                file_actions.push((node.id.clone(), planned.clone()));
                continue;
            };
            let PlannedDirectoryCopyAction::Mutation(action) = tree.as_ref() else {
                return Err(TemporaryReservationError::BlockedPlan);
            };
            let temporary = temporaries.remove(&node.id);
            let wire = PersistedDirectoryCopyAction::new(action, temporary.as_ref())
                .map_err(TemporaryReservationError::TreeRecord)?;
            let recorded = wire
                .decode()
                .map_err(TemporaryReservationError::TreeRecord)?;
            if let Some(temporary) = recorded.temporary() {
                claims.push(FileClaim {
                    resource_id: recorded.resource_id().clone(),
                    path: temporary.path.clone(),
                    kind: FileClaimKind::TreeTemporary,
                });
            }
            records.insert(node.id.clone(), wire);
        }
        if !temporaries.is_empty() {
            return Err(TemporaryReservationError::BlockedPlan);
        }
        let files = build_file_records_for_task(known_files, &file_actions)
            .map_err(TemporaryReservationError::Repository)?;
        let claims = self.with_reserved_temporaries(files.values(), claims)?;
        let operation = TaskOperationDocument::new_directory_copy(
            id,
            desired_hash,
            records,
            tasks,
            files,
            &graph,
        )
        .map_err(TemporaryReservationError::Operation)?;
        Ok((operation, claims))
    }

    fn with_reserved_temporaries<'a>(
        self,
        legacy_records: impl IntoIterator<Item = &'a RecordedAction>,
        tree_temporaries: impl IntoIterator<Item = FileClaim>,
    ) -> Result<ClaimContext, TemporaryReservationError> {
        use std::collections::BTreeSet;
        if !self.plan.is_executable() {
            return Err(TemporaryReservationError::BlockedPlan);
        }
        let mut claims = self.claims;
        let mut recorded_ids = BTreeSet::new();
        for recorded in legacy_records {
            let matches_plan = self.plan.resource_actions().iter().any(|planned| {
                !matches!(
                    planned,
                    PlannedResourceAction::DirectoryCopy(_) | PlannedResourceAction::Task(_)
                ) && planned.resource_id() == recorded.resource_id()
                    && planned.kind() == recorded.kind()
                    && planned
                        .touched_targets()
                        .into_iter()
                        .collect::<BTreeSet<_>>()
                        == recorded.touched_target_paths().into_iter().collect()
            });
            if !matches_plan || !recorded_ids.insert(recorded.resource_id()) {
                return Err(unavailable(FileClaim {
                    resource_id: recorded.resource_id().clone(),
                    path: recorded.target_path().clone(),
                    kind: FileClaimKind::Target,
                })
                .into());
            }
            if let Some(path) = recorded.temporary_path() {
                claims.add_file(FileClaim {
                    resource_id: recorded.resource_id().clone(),
                    path: path.clone(),
                    kind: FileClaimKind::Temporary,
                })?;
            }
        }

        let mut tree_reservations = BTreeSet::new();
        for entry in tree_temporaries {
            let canonical_path = crate::resolver::resolve_home_alias(
                &claims.declared_home,
                &claims.canonical_home,
                &entry.path,
            )?;
            let eligible = self.plan.resource_actions().iter().any(|action| {
                canonical_path == entry.path
                    && action.resource_id() == &entry.resource_id
                    && entry.kind == FileClaimKind::TreeTemporary
                    && requires_tree_temporary(action)
                    && action
                        .touched_targets()
                        .iter()
                        .any(|path| path.as_path().parent() == entry.path.as_path().parent())
            });
            if !eligible || !tree_reservations.insert(entry.resource_id.clone()) {
                return Err(unavailable(entry).into());
            }
            claims.add_file(entry)?;
        }
        for action in self.plan.resource_actions() {
            if action.kind() == ActionKind::Noop || matches!(action, PlannedResourceAction::Task(_))
            {
                continue;
            }
            let tree = matches!(action, PlannedResourceAction::DirectoryCopy(_));
            let reserved = if tree {
                !requires_tree_temporary(action) || tree_reservations.contains(action.resource_id())
            } else {
                recorded_ids.contains(action.resource_id())
            };
            if !reserved {
                return Err(unavailable(FileClaim {
                    resource_id: action.resource_id().clone(),
                    path: action.touched_targets()[0].clone(),
                    kind: if tree {
                        FileClaimKind::Tree
                    } else {
                        FileClaimKind::Target
                    },
                })
                .into());
            }
        }
        if let Some(issue) = claims.lexical_issues().into_iter().next() {
            return Err(issue.into());
        }
        if !claims.files.iter().any(|claim| claim.kind.tree()) {
            return Ok(claims);
        }
        for file in &claims.files {
            if let Err(issue) = claims.verify_disjoint(file) {
                return Err(issue.into());
            }
            if file.kind.temporary()
                && let Err(issue) = claims.verify_reserved_absence(file)
            {
                return Err(issue.into());
            }
        }
        Ok(claims)
    }
}

fn requires_tree_temporary(action: &PlannedResourceAction) -> bool {
    matches!(
        action.kind(),
        ActionKind::CreateDirectoryCopy | ActionKind::ReplaceDirectoryCopy
    )
}

fn unavailable(file: FileClaim) -> ClaimIssue {
    ClaimIssue {
        other: file.path.as_path().to_owned(),
        file,
        kind: ClaimIssueKind::Unavailable,
    }
}

fn diagnostic(issue: ClaimIssue) -> Diagnostic {
    Diagnostic::DirectoryCopyBlocked {
        resource_id: issue.file.resource_id,
        target_path: issue.file.path,
        reason: match issue.kind {
            ClaimIssueKind::Overlap => DirectoryCopyBlockReason::PathConflict(issue.other),
            ClaimIssueKind::Unavailable => {
                DirectoryCopyBlockReason::DisjointnessUnavailable(issue.other)
            }
        },
    }
}

#[cfg(all(test, any(target_os = "linux", windows)))]
mod tests {
    use super::*;
    use crate::declaration::environment_config::EnvironmentConfig;
    #[cfg(target_os = "linux")]
    use crate::domain::hashes::directory_copy_definition_hash;
    use crate::domain::ids::FullyQualifiedResourceId;
    use crate::domain::paths::ResolvedPath;
    use crate::resolver::ResolverContext;
    use crate::resolver::directory_copy::resolve_candidate;
    use std::fs;
    use std::path::PathBuf;
    use std::time::SystemTime;

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let unique = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let root =
                std::env::temp_dir().join(format!("loadout-wu4-{}-{unique}", std::process::id()));
            fs::create_dir(&root).unwrap();
            for dir in [
                "home",
                "runtime",
                "state",
                "profiles",
                "store",
                "store/source",
            ] {
                fs::create_dir(root.join(dir)).unwrap();
            }
            fs::write(root.join("runtime/runtime.yaml"), "").unwrap();
            fs::write(root.join("environment.yaml"), "").unwrap();
            fs::write(root.join("store/source/data"), "fixture").unwrap();
            let fixture = Self(
                ResolvedPath::from_platform_canonicalized(fs::canonicalize(&root).unwrap())
                    .unwrap()
                    .into_path_buf(),
            );
            fixture.profile(true);
            fixture
        }

        fn profile(&self, tree: bool) {
            let declarations = if tree {
                r#"
  tree:
    type: file
    properties: { kind: directory, operation: copy, source: { store: main, path: source }, target: ~/target }
"#
            } else {
                " {}\n"
            };
            fs::write(
                self.0.join("profiles/base.yaml"),
                format!("schema_version: 8\nid: base\nresources:{declarations}"),
            )
            .unwrap();
            fs::write(
                self.0.join("profiles/independent.yaml"),
                "schema_version: 8\nid: independent\nresources: {}\n",
            )
            .unwrap();
        }

        fn context(&self) -> ResolverContext {
            ResolverContext::new(
                self.0.join("home"),
                self.0.join("runtime/runtime.yaml"),
                self.0.join("environment.yaml"),
                self.0.join("state"),
            )
            .unwrap()
        }

        fn candidate(&self, stores: &str) -> DirectoryCopyCandidate {
            let environment = EnvironmentConfig::parse(&format!(
                "schema_version: 2\ndefault_profile: base\nprofile_discovery: {{ paths: [profiles] }}\nstores:{stores}"
            )).unwrap();
            resolve_candidate(&self.context(), &environment, None).unwrap()
        }

        fn claim(&self, name: &str, kind: FileClaimKind) -> FileClaim {
            FileClaim {
                resource_id: FullyQualifiedResourceId::parse("base/tree").unwrap(),
                path: ResolvedPath::new(self.0.join("home").join(name)).unwrap(),
                kind,
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    const MAIN: &str = "\n  main: { type: local, properties: { path: store } }\n";

    #[test]
    fn directory_copy_candidate_mixed_plan_checks_file_link_source_before_observe() {
        use crate::application::queries::{
            DeclarationRequest, QueryError, directory_copy as query,
        };
        use crate::inspection::task_approval::ApprovalSet;
        use crate::test_support::{forbid_mutation, forbid_target_inspection};

        let fixture = Fixture::new();
        write_environment(&fixture, MAIN);
        let profile = fixture.0.join("profiles/base.yaml");
        let files = fs::read_to_string(&profile).unwrap() + "
  link:
    type: file
    properties: { kind: file, operation: link, source: { store: main, path: absent }, target: ~/link }
";
        fs::write(&profile, &files).unwrap();
        let request = DeclarationRequest {
            context: fixture.context(),
            root: None,
        };
        let approvals = ApprovalSet::new(&[]);
        {
            let _no_writes = forbid_mutation();
            let plan = query::plan(&request, &approvals, &mut |_, _, _| {}).unwrap();
            assert!(plan.plan.is_executable(), "{:?}", plan.plan.diagnostics());
        }
        fs::write(
            &profile,
            files
                + "
  job:
    type: task
    properties:
      observe:
        run: { process: { executable: /bin/check, arguments: [] } }
        working_directory: ~/
      apply:
        run: { process: { executable: /bin/apply, arguments: [] } }
        working_directory: ~/
      persistent: true
",
        )
        .unwrap();

        {
            let _no_writes = forbid_mutation();
            let _no_targets = forbid_target_inspection();
            let missing_source = |error| {
                matches!(error,
                    QueryError::Resolution(ResolverError::SourceVerification { resource_id, .. })
                    if resource_id.as_str() == "base/link"
                )
            };
            assert!(missing_source(query::prepare_plan(&request).unwrap_err()));
            assert!(missing_source(
                query::plan(&request, &approvals, &mut |_, _, _| {
                    panic!("observe must not run when Source is missing");
                })
                .unwrap_err()
            ));
            assert_eq!(
                fs::read_dir(request.context.state_directory().as_path())
                    .unwrap()
                    .count(),
                0
            );
        }
        fs::write(fixture.0.join("store/absent"), "available source").unwrap();
        assert_eq!(query::prepare_plan(&request).unwrap().len(), 1);
    }

    #[test]
    fn directory_copy_candidate_plan_reports_an_unsafe_parent_before_reading_the_tree() {
        use crate::application::queries::{DeclarationRequest, directory_copy as query};
        use crate::domain::actual::ParentSafety;
        use crate::inspection::task_approval::ApprovalSet;
        use crate::test_support::{forbid_mutation, forbid_target_inspection};

        let fixture = Fixture::new();
        write_environment(&fixture, MAIN);
        let parent = fixture.0.join("home").join("parent");
        fs::write(&parent, "ordinary file").unwrap();
        let profile = fixture.0.join("profiles/base.yaml");
        let body = fs::read_to_string(&profile).unwrap();
        fs::write(&profile, body.replace("~/target", "~/parent/target")).unwrap();
        let request = DeclarationRequest {
            context: fixture.context(),
            root: None,
        };
        let _readonly = forbid_mutation();
        let _no_tree = forbid_target_inspection();
        let report = query::plan(&request, &ApprovalSet::new(&[]), &mut |_, _, _| {}).unwrap();
        assert!(matches!(report.plan.diagnostics(),
            [Diagnostic::DirectoryCopyBlocked {
                reason: DirectoryCopyBlockReason::UnexpectedTarget(DirectoryCopyTarget::UnsafeParent {
                    path, safety: ParentSafety::NotDirectory,
                }), ..
            }] if *path == parent
        ));
    }

    #[test]
    fn directory_copy_candidate_queries_keep_their_read_sets() {
        use crate::application::queries::{
            DeclarationRequest, ValidationRequest, ValidationSelection, directory_copy as query,
        };
        use crate::inspection::task_approval::ApprovalSet;
        use crate::test_support::{
            forbid_desired_dependencies, forbid_mutation, forbid_target_inspection,
        };

        let fixture = Fixture::new();
        write_environment(&fixture, MAIN);
        let request = DeclarationRequest {
            context: fixture.context(),
            root: None,
        };
        let state = request
            .context
            .state_directory()
            .as_path()
            .join("state.json");
        fs::write(&state, "invalid state that Desired must ignore").unwrap();
        {
            let _readonly = forbid_mutation();
            let _no_target = forbid_target_inspection();
            let validation = query::validate(&ValidationRequest {
                context: fixture.context(),
                selection: ValidationSelection::All,
            })
            .unwrap();
            assert_eq!(validation.profiles.len(), 2);
            assert!(validation.profiles.iter().all(|(_, result)| result.is_ok()));
            let desired = query::desired_resources(&request).unwrap();
            assert_eq!(
                desired.directory_copies[0].resource_id.as_str(),
                "base/tree"
            );
            assert_eq!(desired.existing.orchestration.len(), 1);
            assert!(query::known_resources(request.context.state_directory()).is_err());
            assert!(query::status(&request, &ApprovalSet::new(&[]), &mut |_, _, _| {}).is_err());
        }
        fs::remove_file(&state).unwrap();
        {
            let _readonly = forbid_mutation();
            let approvals = ApprovalSet::new(&[]);
            let plan = query::plan(&request, &approvals, &mut |_, _, _| {}).unwrap();
            assert_eq!(
                plan.plan.resource_actions()[0].kind(),
                ActionKind::CreateDirectoryCopy
            );
        }
        assert_eq!(
            fs::read_dir(request.context.state_directory().as_path())
                .unwrap()
                .count(),
            0
        );
        assert_eq!(
            fs::read_dir(request.context.home_directory().as_path())
                .unwrap()
                .count(),
            0
        );

        apply_fixture(&fixture, true, &mut Vec::new()).unwrap();
        fs::rename(fixture.0.join("store"), fixture.0.join("old-store")).unwrap();
        fs::rename(fixture.0.join("profiles"), fixture.0.join("old-profiles")).unwrap();
        fs::remove_file(fixture.0.join("environment.yaml")).unwrap();
        let before = fs::read(&state).unwrap();
        {
            let _readonly = forbid_mutation();
            let _no_declarations = forbid_desired_dependencies();
            {
                let _no_target = forbid_target_inspection();
                let known = query::known_resources(request.context.state_directory()).unwrap();
                assert_eq!(known.directory_copies[0].resource_id.as_str(), "base/tree");
            }
            let approvals = ApprovalSet::new(&[]);
            let diff = query::diff(
                request.context.home_directory(),
                request.context.state_directory(),
                &approvals,
                &mut |_, _, _| {},
            )
            .unwrap();
            let tree = &diff.directory_copies[0];
            assert!(matches!(
                tree.actual,
                Some(query::DirectoryCopyObservation::Expected(_))
            ));
            assert_eq!(tree.target_changes, Some(Vec::new()));
            assert_eq!(tree.source_changes, None);
        }
        assert_eq!(fs::read(&state).unwrap(), before);
        let _no_target = forbid_target_inspection();
        let partial = query::status(&request, &ApprovalSet::new(&[]), &mut |_, _, _| {}).unwrap();
        assert!(partial.existing.desired_error.is_some());
        assert!(partial.directory_copies.is_empty());
    }

    #[test]
    fn directory_copy_candidate_status_compares_both_trees_independently_of_definition() {
        use crate::application::queries::{DeclarationRequest, directory_copy as query};
        use crate::inspection::task_approval::ApprovalSet;
        use query::TreeChangeKind::{Added, Changed, Removed};

        let fixture = Fixture::new();
        write_environment(&fixture, MAIN);
        let source = fixture.0.join("store/source");
        fs::create_dir(source.join("old-empty")).unwrap();
        fs::write(source.join("type"), "old file").unwrap();
        apply_fixture(&fixture, true, &mut Vec::new()).unwrap();
        let revised = fixture.0.join("store/revised");
        fs::create_dir_all(revised.join("new-empty")).unwrap();
        fs::create_dir(revised.join("type")).unwrap();
        fs::write(revised.join("data"), "changed").unwrap();
        let profile = fixture.0.join("profiles/base.yaml");
        let body = fs::read_to_string(&profile).unwrap();
        fs::write(profile, body.replace("path: source", "path: revised")).unwrap();
        let target = fixture.0.join("home/target");
        fs::create_dir(target.join("operator-empty")).unwrap();
        fs::remove_file(target.join("type")).unwrap();

        let request = DeclarationRequest {
            context: fixture.context(),
            root: None,
        };
        let approvals = ApprovalSet::new(&[]);
        let status = query::status(&request, &approvals, &mut |_, _, _| {}).unwrap();
        let tree = &status.directory_copies[0];
        assert_ne!(
            tree.desired.as_ref().unwrap().definition,
            tree.known.as_ref().unwrap().definition
        );
        let expected = |path: &str, change| query::TreeChange {
            path: vec![path.into()],
            change,
        };
        assert_eq!(
            tree.source_changes.as_deref().unwrap(),
            [
                expected("data", Changed),
                expected("new-empty", Added),
                expected("old-empty", Removed),
                expected("type", Changed),
            ]
        );
        assert_eq!(
            tree.target_changes.as_deref().unwrap(),
            [expected("operator-empty", Added), expected("type", Removed),]
        );
        assert!(matches!(
            tree.actual,
            Some(query::DirectoryCopyObservation::OtherTree(_))
        ));

        fs::rename(&target, fixture.0.join("moved-target")).unwrap();
        let status = query::status(&request, &approvals, &mut |_, _, _| {}).unwrap();
        let missing = &status.directory_copies[0];
        assert_eq!(
            missing.actual,
            Some(query::DirectoryCopyObservation::Missing)
        );
        assert!(missing.target_changes.is_none());
        assert_eq!(missing.source_changes, tree.source_changes);
        fs::write(&target, "other entry").unwrap();
        let status = query::status(&request, &approvals, &mut |_, _, _| {}).unwrap();
        assert_eq!(
            status.directory_copies[0].actual,
            Some(query::DirectoryCopyObservation::NonDirectory)
        );
        assert!(status.directory_copies[0].target_changes.is_none());

        fs::remove_file(&target).unwrap();
        fs::create_dir(&target).unwrap();
        let unsafe_entry = target.join("data");
        #[cfg(target_os = "linux")]
        std::os::unix::fs::symlink(source.join("data"), &unsafe_entry).unwrap();
        #[cfg(windows)]
        {
            fs::write(&unsafe_entry, "payload").unwrap();
            fs::write(target.join("data:other-stream"), "extra").unwrap();
        }
        let status = query::status(&request, &approvals, &mut |_, _, _| {}).unwrap();
        let unsafe_entry = ResolvedPath::new(unsafe_entry).unwrap().into_path_buf();
        assert_eq!(
            status.directory_copies[0].actual,
            Some(query::DirectoryCopyObservation::UnsafeTree { path: unsafe_entry })
        );
        assert!(status.directory_copies[0].target_changes.is_none());
        assert!(!status.existing.has_unavailable_observation);

        let unavailable_home = fixture.claim("missing-home", FileClaimKind::Tree).path;
        let diff = query::diff(
            &unavailable_home,
            request.context.state_directory(),
            &approvals,
            &mut |_, _, _| {},
        )
        .unwrap();
        assert!(diff.existing.has_unavailable_observation);
        assert!(matches!(
            diff.directory_copies[0].actual,
            Some(query::DirectoryCopyObservation::Unavailable { .. })
        ));
        assert!(diff.directory_copies[0].target_changes.is_none());
    }

    #[test]
    fn directory_copy_candidate_inspection_never_recovers_the_active_operation() {
        use crate::application::apply::apply_directory_copy_candidate;
        use crate::application::queries::{
            DeclarationRequest, QueryError, directory_copy as query,
        };
        use crate::application::task_backend::MixedApplyOutcome;
        use crate::inspection::task_approval::ApprovalSet;
        use crate::state::task_document::TaskLockedDocument;
        use crate::test_support::forbid_mutation;

        let fixture = Fixture::new();
        write_environment(&fixture, MAIN);
        let candidate = fixture.candidate(MAIN);
        let planned = plan(&candidate, &[]);
        let temporary = reserve_tree_temporaries(&planned.plan).unwrap();
        let (operation, _) = planned
            .prepare_operation(
                "prior-tree-operation".into(),
                candidate.desired_hash().unwrap().as_str().into(),
                &KnownState::empty(),
                BTreeMap::new(),
                temporary,
            )
            .unwrap();
        let request = DeclarationRequest {
            context: fixture.context(),
            root: None,
        };
        let state_directory = request.context.state_directory();
        let mut locked = TaskLockedDocument::open_directory_copy(state_directory.clone()).unwrap();
        locked.begin_directory_copy_operation(operation).unwrap();
        drop(locked);
        let state_path = state_directory.as_path().join("state.json");
        let snapshot = fs::read(&state_path).unwrap();
        let approvals = ApprovalSet::new(&[]);
        {
            let _readonly = forbid_mutation();
            let status = query::status(&request, &approvals, &mut |_, _, _| {}).unwrap();
            let summary = status
                .existing
                .active_operation
                .unwrap()
                .action_summaries()
                .unwrap();
            assert_eq!(summary[0].kind, ActionKind::CreateDirectoryCopy);
            assert_eq!(
                summary[0].status,
                crate::state::task_record::TaskActionStatusRecord::Pending
            );
            let diff = query::diff(
                request.context.home_directory(),
                state_directory,
                &approvals,
                &mut |_, _, _| {},
            )
            .unwrap();
            assert_eq!(
                diff.existing.active_operation.unwrap().id(),
                "prior-tree-operation"
            );
            assert!(
                matches!(query::plan(&request, &approvals, &mut |_, _, _| {}), Err(QueryError::TaskOperationActive(id)) if id == "prior-tree-operation")
            );
        }
        assert_eq!(fs::read(state_path).unwrap(), snapshot);

        let mut recovered = Vec::new();
        let outcome = apply_directory_copy_candidate(
            &request,
            |_, _| false,
            &mut |report| {
                use crate::state::task_record::TaskActionStatusRecord;
                assert_eq!(report.effects.len(), 1);
                let effect = &report.effects[0];
                assert_eq!(effect.resource_id, "base/tree");
                assert_eq!(effect.from, TaskActionStatusRecord::Pending);
                assert_eq!(effect.to, TaskActionStatusRecord::Failed);
                assert!(!effect.temporary_cleaned);
                recovered.push(report.operation_id.clone());
            },
            &mut |issue| panic!("{issue:?}"),
            &mut |issue| panic!("{issue}"),
        )
        .unwrap();
        assert_eq!(recovered, ["prior-tree-operation"]);
        assert_eq!(outcome.outcome, Some(MixedApplyOutcome::Declined));
        assert_eq!(
            outcome.plan.resource_actions()[0].kind(),
            ActionKind::CreateDirectoryCopy
        );
        assert_eq!(
            fs::read_dir(request.context.home_directory().as_path())
                .unwrap()
                .count(),
            0
        );
    }

    fn apply_fixture(
        fixture: &Fixture,
        confirm: bool,
        issues: &mut Vec<String>,
    ) -> Result<
        crate::application::apply::CandidateFileApply,
        crate::application::apply::CandidateFileApplyError,
    > {
        let request = super::super::queries::DeclarationRequest {
            context: fixture.context(),
            root: None,
        };
        crate::application::apply::apply_directory_copy_candidate(
            &request,
            |_, _| confirm,
            &mut |_| {},
            &mut |issue| panic!("unexpected claim issue: {issue:?}"),
            &mut |issue| issues.push(issue.to_owned()),
        )
    }

    fn write_environment(fixture: &Fixture, stores: &str) {
        fs::write(fixture.0.join("environment.yaml"), format!(
            "schema_version: 2\ndefault_profile: base\nprofile_discovery: {{ paths: [profiles] }}\nstores:{stores}"
        )).unwrap();
    }

    #[test]
    fn directory_copy_staging_faults_preserve_old_target_and_known() {
        use crate::application::task_backend::MixedApplyOutcome;
        use crate::state::operation::ActionStatus;
        use crate::state::task_document::TaskStateDocument;
        use crate::test_support::{ExecutionBoundary, on_execution_boundary_after};

        for (boundary, skipped, failed_path, started) in [
            (ExecutionBoundary::BeforeTemporaryCreation, 0, "", false),
            (ExecutionBoundary::AfterTemporaryCreation, 0, "", true),
            (ExecutionBoundary::BeforeFileSync, 0, "child/nested", true),
            (ExecutionBoundary::BeforeDirectorySync, 0, "child", true),
            (ExecutionBoundary::BeforeDirectorySync, 1, "", true),
            (ExecutionBoundary::BeforeDirectorySync, 2, "home", true),
        ] {
            let fixture = Fixture::new();
            write_environment(&fixture, MAIN);
            let mut issues = Vec::new();
            apply_fixture(&fixture, true, &mut issues).unwrap();
            let context = fixture.context();
            let state_directory = context.state_directory();
            let before = TaskStateDocument::load_directory_copy(state_directory).unwrap();
            let updated = fixture.0.join("store/source");
            // One nested file makes every required sync observable without relying on sibling enumeration order.
            fs::remove_file(updated.join("data")).unwrap();
            fs::create_dir(updated.join("child")).unwrap();
            fs::write(updated.join("child/nested"), "nested").unwrap();

            let _fault = on_execution_boundary_after(boundary, skipped, || {
                Err(std::io::Error::other("injected staging failure"))
            });
            let result = apply_fixture(&fixture, true, &mut issues).unwrap();
            let state = TaskStateDocument::load_directory_copy(state_directory).unwrap();
            let home = fixture.0.join("home");
            assert_eq!(fs::read(home.join("target/data")).unwrap(), b"fixture");
            assert_eq!(
                state.directory_copy_known().unwrap(),
                before.directory_copy_known().unwrap()
            );
            assert_eq!(state.topology().unwrap(), before.topology().unwrap());
            assert!(
                issues
                    .iter()
                    .any(|issue| issue.contains("injected staging failure")),
                "{issues:?}"
            );
            if !started {
                assert_eq!(result.outcome, Some(MixedApplyOutcome::Failed(Vec::new())));
                assert!(state.operation().is_none());
                assert_eq!(fs::read_dir(&home).unwrap().count(), 1);
                continue;
            }
            assert_eq!(
                result.outcome,
                Some(MixedApplyOutcome::Uncertain(Vec::new()))
            );
            let action = state
                .operation()
                .unwrap()
                .directory_copy_action("base/tree")
                .unwrap()
                .unwrap();
            assert_eq!(action.status(), ActionStatus::Uncertain);
            assert!(!action.progress().temporary_staged);
            assert!(!action.progress().removal_started);
            assert!(!action.progress().publication_attempted);
            let temporary = action.temporary().unwrap().path.as_path();
            assert!(temporary.is_dir());
            if matches!(
                boundary,
                ExecutionBoundary::BeforeFileSync | ExecutionBoundary::BeforeDirectorySync
            ) {
                let path = match failed_path {
                    "home" => home,
                    "" => temporary.to_owned(),
                    "child/nested" => temporary.join("child").join("nested"),
                    _ => temporary.join(failed_path),
                };
                let expected = format!("cannot make {} durable", path.display());
                assert!(
                    issues.iter().any(|issue| issue.contains(&expected)),
                    "{path:?}: {issues:?}"
                );
            }
        }
    }

    #[test]
    fn directory_copy_staging_requires_exact_names_before_removing_the_old_target() {
        use crate::application::task_backend::MixedApplyOutcome;
        use crate::state::task_document::TaskStateDocument;
        use crate::test_support::{ExecutionBoundary, on_execution_boundary};

        let fixture = Fixture::new();
        write_environment(&fixture, MAIN);
        let mut issues = Vec::new();
        apply_fixture(&fixture, true, &mut issues).unwrap();
        let context = fixture.context();
        let state_directory = context.state_directory();
        let before = TaskStateDocument::load_directory_copy(state_directory).unwrap();
        fs::write(fixture.0.join("store/source/data"), "updated").unwrap();

        let home = fixture.0.join("home");
        let _rename = on_execution_boundary(ExecutionBoundary::BeforeDirectorySync, {
            let home = home.clone();
            move || {
                let temporary = home
                    .read_dir()?
                    .map(|entry| entry.map(|entry| entry.path()))
                    .collect::<std::io::Result<Vec<_>>>()?
                    .into_iter()
                    .find(|entry| !entry.ends_with("target"))
                    .expect("stage root exists before sync");
                // Use a distinct intermediate name so case-insensitive filesystems also perform the rename.
                fs::rename(temporary.join("data"), temporary.join("intermediate"))?;
                fs::rename(temporary.join("intermediate"), temporary.join("DATA"))
            }
        });
        let result = apply_fixture(&fixture, true, &mut issues).unwrap();
        assert_eq!(
            result.outcome,
            Some(MixedApplyOutcome::Uncertain(Vec::new()))
        );
        let after = TaskStateDocument::load_directory_copy(state_directory).unwrap();
        let action = after
            .operation()
            .unwrap()
            .directory_copy_action("base/tree")
            .unwrap()
            .unwrap();
        assert!(!action.progress().temporary_staged);
        assert!(!action.progress().removal_started);
        assert!(!action.progress().publication_attempted);
        let temporary = action.temporary().unwrap().path.as_path();
        let fingerprint_error = format!("{}: whole-tree fingerprint changed", temporary.display());
        assert!(
            issues
                .iter()
                .any(|issue| issue.contains(&fingerprint_error)),
            "{issues:?}"
        );
        let entry = temporary.read_dir().unwrap().next().unwrap().unwrap();
        assert_eq!(entry.file_name(), "DATA");
        assert_eq!(fs::read(entry.path()).unwrap(), b"updated");
        assert_eq!(fs::read(home.join("target/data")).unwrap(), b"fixture");
        assert_eq!(
            after.directory_copy_known().unwrap(),
            before.directory_copy_known().unwrap()
        );
        assert_eq!(after.topology().unwrap(), before.topology().unwrap());
    }

    #[test]
    fn directory_copy_replacement_sync_faults_preserve_durable_evidence() {
        use crate::application::apply::CandidateFileApplyError;
        use crate::application::task_backend::{MixedApplyOutcome, TaskApplyPreparationError};
        use crate::state::directory_copy::TemporaryCleanupGuard;
        use crate::state::operation::ActionStatus;
        use crate::state::task_document::TaskStateDocument;
        use crate::test_support::{ExecutionBoundary, on_execution_boundary_after};

        // Staging syncs the root and its parent before deletion or publication can sync either parent again.
        for (skipped, target_exists, publication_attempted) in
            [(2, true, false), (3, false, false), (4, true, true)]
        {
            let fixture = Fixture::new();
            write_environment(&fixture, MAIN);
            let mut issues = Vec::new();
            apply_fixture(&fixture, true, &mut issues).unwrap();
            let context = fixture.context();
            let state_directory = context.state_directory();
            let before = TaskStateDocument::load_directory_copy(state_directory).unwrap();
            let home = fixture.0.join("home");
            let target = home.join("target");
            let source = fixture.0.join("store/source");
            fs::write(source.join("data"), "updated").unwrap();

            {
                let _fault = on_execution_boundary_after(
                    ExecutionBoundary::BeforeDirectorySync,
                    skipped,
                    || Err(std::io::Error::other("injected replacement sync failure")),
                );
                let result = apply_fixture(&fixture, true, &mut issues).unwrap();
                assert_eq!(
                    result.outcome,
                    Some(MixedApplyOutcome::Uncertain(Vec::new()))
                );
            }
            let state = TaskStateDocument::load_directory_copy(state_directory).unwrap();
            let action = state
                .operation()
                .unwrap()
                .directory_copy_action("base/tree")
                .unwrap()
                .unwrap();
            let temporary = action.temporary().unwrap().path.as_path();
            assert_eq!(action.status(), ActionStatus::Uncertain);
            assert!(action.progress().temporary_staged);
            assert!(action.progress().removal_started);
            assert_eq!(
                action.progress().publication_attempted,
                publication_attempted
            );
            assert!(!action.progress().publication_verified);
            assert_eq!(
                action.progress().temporary_cleanup_guard,
                Some(TemporaryCleanupGuard::Checking)
            );
            assert_eq!(
                state.directory_copy_known().unwrap(),
                before.directory_copy_known().unwrap()
            );
            assert_eq!(state.topology().unwrap(), before.topology().unwrap());
            assert_eq!(target.is_dir(), target_exists);
            assert_eq!(temporary.is_dir(), !publication_attempted);
            if publication_attempted {
                assert_eq!(fs::read(target.join("data")).unwrap(), b"updated");
            } else {
                assert!(!target.join("data").exists());
                assert_eq!(fs::read(temporary.join("data")).unwrap(), b"updated");
            }
            assert!(
                issues
                    .iter()
                    .any(|issue| issue.contains("injected replacement sync failure")),
                "{issues:?}"
            );

            fs::rename(source, fixture.0.join("preserved-source")).unwrap();
            assert!(matches!(
                apply_fixture(&fixture, true, &mut issues),
                Err(CandidateFileApplyError::Preparation(
                    TaskApplyPreparationError::Unresolved(_)
                ))
            ));
            assert_eq!(target.is_dir(), target_exists);
            assert_eq!(temporary.is_dir(), !publication_attempted);
            if target_exists {
                fs::rename(&target, fixture.0.join("preserved-target")).unwrap();
            }
            if !publication_attempted {
                fs::rename(temporary, fixture.0.join("preserved-temporary")).unwrap();
            }
            assert!(matches!(
                apply_fixture(&fixture, true, &mut issues),
                Err(CandidateFileApplyError::Input(_))
            ));
            let recovered = TaskStateDocument::load_directory_copy(state_directory).unwrap();
            assert!(recovered.operation().is_none());
            assert_eq!(
                recovered.directory_copy_known().unwrap(),
                before.directory_copy_known().unwrap()
            );
            assert_eq!(recovered.topology().unwrap(), before.topology().unwrap());
            assert_eq!(fs::read_dir(&home).unwrap().count(), 0);
        }
    }

    #[test]
    fn directory_copy_replacement_state_write_faults_require_the_durable_checkpoint() {
        use crate::application::apply::CandidateFileApplyError;
        use crate::application::task_backend::TaskApplyPreparationError;
        use crate::state::directory_copy::TemporaryCleanupGuard;
        use crate::state::operation::ActionStatus;
        use crate::state::repository::{
            MigrationPublicationFault, fail_migration_publication_after_for_test,
        };
        use crate::state::task_document::{TaskLockedDocument, TaskStateDocument};

        // Fail the staged checkpoint, each guard arm, publication verification, guard clear, and Known commit.
        for successful_writes in [1, 3, 6, 7, 8, 9] {
            let renamed = successful_writes >= 7;
            let verified = successful_writes >= 8;
            let fixture = Fixture::new();
            write_environment(&fixture, MAIN);
            let mut issues = Vec::new();
            apply_fixture(&fixture, true, &mut issues).unwrap();
            let context = fixture.context();
            let state_directory = context.state_directory();
            let before = TaskStateDocument::load_directory_copy(state_directory).unwrap();
            let known = before.directory_copy_known().unwrap();
            let source = fixture.0.join("store/source");
            let target = fixture.0.join("home/target");
            fs::write(source.join("data"), "updated").unwrap();
            let candidate = fixture.candidate(MAIN);
            let planned = plan(&candidate, &known);
            let temporaries = reserve_tree_temporaries(&planned.plan).unwrap();
            let (operation, claims) = planned
                .prepare_operation(
                    "replacement-commit-failure".into(),
                    candidate.desired_hash().unwrap().as_str().into(),
                    &before.file_known().unwrap(),
                    BTreeMap::new(),
                    temporaries,
                )
                .unwrap();
            let mut locked =
                TaskLockedDocument::open_directory_copy(state_directory.clone()).unwrap();
            locked.begin_directory_copy_operation(operation).unwrap();
            {
                let _fault = fail_migration_publication_after_for_test(
                    MigrationPublicationFault::Replace,
                    successful_writes,
                );
                let error = execute_tree(
                    &mut locked,
                    "base/tree",
                    &claims,
                    candidate.store_roots.values().next(),
                )
                .unwrap_err();
                assert!(matches!(&error, TreeActionError::State(_)));
                assert!(
                    error
                        .to_string()
                        .contains("injected migration publication failure"),
                    "{error}"
                );
            }
            drop(locked);
            let state = TaskStateDocument::load_directory_copy(state_directory).unwrap();
            let action = state
                .operation()
                .unwrap()
                .directory_copy_action("base/tree")
                .unwrap()
                .unwrap();
            let temporary = action.temporary().unwrap().path.as_path();
            assert_eq!(action.status(), ActionStatus::Running);
            assert_eq!(action.progress().temporary_staged, successful_writes >= 2);
            assert_eq!(action.progress().removal_started, successful_writes >= 3);
            assert_eq!(
                action.progress().publication_attempted,
                successful_writes >= 6
            );
            assert_eq!(action.progress().publication_verified, verified);
            assert_eq!(
                action.progress().temporary_cleanup_guard,
                Some(if matches!(successful_writes, 1 | 3 | 6 | 9) {
                    TemporaryCleanupGuard::Clear
                } else {
                    TemporaryCleanupGuard::Checking
                })
            );
            assert_eq!(state.directory_copy_known().unwrap(), known);
            assert_eq!(state.topology().unwrap(), before.topology().unwrap());
            if successful_writes == 6 {
                assert!(!target.exists());
            } else {
                assert_eq!(
                    fs::read_to_string(target.join("data")).unwrap(),
                    if renamed { "updated" } else { "fixture" }
                );
            }
            assert_eq!(temporary.is_dir(), !renamed);

            fs::rename(source, fixture.0.join("preserved-source")).unwrap();
            if successful_writes == 1 {
                assert!(matches!(
                    apply_fixture(&fixture, true, &mut issues),
                    Err(CandidateFileApplyError::Preparation(
                        TaskApplyPreparationError::Unresolved(_)
                    ))
                ));
                assert_eq!(fs::read(temporary.join("data")).unwrap(), b"updated");
                fs::rename(temporary, fixture.0.join("preserved-stage")).unwrap();
            }
            if renamed && !verified {
                assert!(matches!(
                    apply_fixture(&fixture, true, &mut issues),
                    Err(CandidateFileApplyError::Preparation(
                        TaskApplyPreparationError::Unresolved(_)
                    ))
                ));
                assert_eq!(fs::read(target.join("data")).unwrap(), b"updated");
                fs::rename(&target, fixture.0.join("preserved-target")).unwrap();
            }
            if verified && successful_writes == 8 {
                let published = fixture.0.join("verified-target");
                fs::rename(&target, &published).unwrap();
                fs::write(&target, "operator entry").unwrap();
                assert!(matches!(
                    apply_fixture(&fixture, true, &mut issues),
                    Err(CandidateFileApplyError::Preparation(
                        TaskApplyPreparationError::Unresolved(_)
                    ))
                ));
                assert_eq!(fs::read(&target).unwrap(), b"operator entry");
                assert_eq!(
                    TaskStateDocument::load_directory_copy(state_directory)
                        .unwrap()
                        .directory_copy_known()
                        .unwrap(),
                    known
                );
                fs::rename(&target, fixture.0.join("preserved-operator-entry")).unwrap();
                fs::rename(published, &target).unwrap();
            }
            assert!(matches!(
                apply_fixture(&fixture, true, &mut issues),
                Err(CandidateFileApplyError::Input(_))
            ));
            let recovered = TaskStateDocument::load_directory_copy(state_directory).unwrap();
            assert!(recovered.operation().is_none());
            assert!(!temporary.exists());
            assert_eq!(recovered.topology().unwrap(), before.topology().unwrap());
            if verified {
                assert_eq!(
                    recovered.directory_copy_known().unwrap(),
                    [action.final_effect().unwrap().clone()]
                );
            } else {
                assert_eq!(recovered.directory_copy_known().unwrap(), known);
            }
        }
    }

    #[test]
    fn directory_copy_cleanup_sync_fault_leaves_uncertain_until_durable_absence() {
        use crate::application::apply::CandidateFileApplyError;
        use crate::application::task_backend::TaskApplyPreparationError;
        use crate::state::directory_copy::DirectoryCopyTransition as Transition;
        use crate::state::operation::ActionStatus;
        use crate::state::task_document::{TaskLockedDocument, TaskStateDocument};
        use crate::test_support::{ExecutionBoundary, on_execution_boundary};

        let fixture = Fixture::new();
        write_environment(&fixture, MAIN);
        let source = fixture.0.join("store/source");
        fs::remove_file(source.join("data")).unwrap();
        let candidate = fixture.candidate(MAIN);
        let planned = plan(&candidate, &[]);
        let temporaries = reserve_tree_temporaries(&planned.plan).unwrap();
        let temporary = temporaries["base/tree"].path.clone();
        let (operation, _) = planned
            .prepare_operation(
                "interrupted-cleanup".into(),
                candidate.desired_hash().unwrap().as_str().into(),
                &KnownState::empty(),
                BTreeMap::new(),
                temporaries,
            )
            .unwrap();
        let context = fixture.context();
        let state_directory = context.state_directory();
        let mut locked = TaskLockedDocument::open_directory_copy(state_directory.clone()).unwrap();
        locked.begin_directory_copy_operation(operation).unwrap();
        locked
            .record_directory_copy_progress("base/tree", Transition::Running)
            .unwrap();
        fs::create_dir(temporary.as_path()).unwrap();
        locked
            .record_directory_copy_progress("base/tree", Transition::Staged)
            .unwrap();
        drop(locked);
        fs::rename(source, fixture.0.join("preserved-source")).unwrap();

        let mut issues = Vec::new();
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::symlink;

            let alias = fixture.0.join("protected");
            symlink(fixture.0.join("store"), &alias).unwrap();
            write_environment(
                &fixture,
                &format!("{MAIN}  extra: {{ type: local, properties: {{ path: protected }} }}\n"),
            );
            let home = fixture.0.join("home");
            let competing = home.join("competing");
            let held = home.join("held-competing");
            fs::create_dir(&competing).unwrap();
            let profile = fixture.0.join("profiles/base.yaml");
            let declarations = fs::read_to_string(&profile).unwrap();
            fs::write(
                &profile,
                format!(
                    "{declarations}\n  other:\n    type: file\n    properties: {{ kind: directory, operation: copy, source: {{ store: main, path: source }}, target: ~/competing/other }}\n"
                ),
            )
            .unwrap();
            for protected in [true, false] {
                let path = if protected { &alias } else { &competing };
                {
                    let path = path.clone();
                    let home = home.clone();
                    let held = held.clone();
                    let _hook = on_execution_boundary(
                        ExecutionBoundary::BeforeTreeRemovalRecheck,
                        move || {
                            if protected {
                                fs::remove_file(&path)?;
                            } else {
                                fs::rename(&path, held)?;
                            }
                            symlink(home, path)
                        },
                    );
                    assert!(matches!(
                        apply_fixture(&fixture, true, &mut issues),
                        Err(CandidateFileApplyError::Preparation(
                            TaskApplyPreparationError::Unresolved(_)
                        ))
                    ));
                }
                assert!(temporary.as_path().is_dir());
                let kind = if protected {
                    "(Overlap)"
                } else {
                    "(Unavailable)"
                };
                assert!(issues.last().unwrap().contains(kind));
                fs::remove_file(path).unwrap();
                if protected {
                    symlink(fixture.0.join("store"), path).unwrap();
                } else {
                    fs::rename(&held, path).unwrap();
                }
            }
            fs::write(&profile, declarations).unwrap();
            fs::remove_dir(competing).unwrap();
        }
        for path_existed in [true, false] {
            assert_eq!(temporary.as_path().is_dir(), path_existed);
            let _fault = on_execution_boundary(ExecutionBoundary::BeforeDirectorySync, || {
                Err(std::io::Error::other(
                    "injected cleanup parent sync failure",
                ))
            });
            assert!(matches!(
                apply_fixture(&fixture, true, &mut issues),
                Err(CandidateFileApplyError::Preparation(
                    TaskApplyPreparationError::Unresolved(_)
                ))
            ));
            let state = TaskStateDocument::load_directory_copy(state_directory).unwrap();
            let action = state
                .operation()
                .unwrap()
                .directory_copy_action("base/tree")
                .unwrap()
                .unwrap();
            assert_eq!(action.status(), ActionStatus::Uncertain);
            assert!(action.progress().temporary_staged);
            assert!(!temporary.as_path().exists());
            assert!(state.directory_copy_known().unwrap().is_empty());
        }
        assert_eq!(
            issues
                .iter()
                .filter(|issue| issue.contains("injected cleanup parent sync failure"))
                .count(),
            2,
            "{issues:?}"
        );
        assert!(matches!(
            apply_fixture(&fixture, true, &mut issues),
            Err(CandidateFileApplyError::Input(_))
        ));
        let recovered = TaskStateDocument::load_directory_copy(state_directory).unwrap();
        assert!(recovered.operation().is_none());
        assert!(recovered.directory_copy_known().unwrap().is_empty());
        assert_eq!(fs::read_dir(fixture.0.join("home")).unwrap().count(), 0);
    }

    #[test]
    fn directory_copy_file_apply_materializes_replaces_and_withdraws_without_old_store() {
        use crate::application::task_backend::MixedApplyOutcome;
        use crate::state::task_document::TaskStateDocument;
        #[cfg(unix)]
        use std::os::unix::fs::PermissionsExt;

        let fixture = Fixture::new();
        write_environment(&fixture, MAIN);
        let home = fixture.0.join("home");
        let source = fixture.0.join("store/source");
        let target = home.join("target");
        let state_dir = fixture.context().state_directory().clone();
        let file = source.join("data");
        #[cfg(unix)]
        fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
        fs::create_dir(source.join("empty")).unwrap();
        let mut issues = Vec::new();

        let declined = apply_fixture(&fixture, false, &mut issues).unwrap();
        assert_eq!(declined.outcome, Some(MixedApplyOutcome::Declined));
        assert!(
            TaskStateDocument::load_directory_copy(&state_dir)
                .unwrap()
                .operation()
                .is_none()
        );
        assert_eq!(fs::read_dir(&home).unwrap().count(), 0);

        let applied = apply_fixture(&fixture, true, &mut issues).unwrap();
        assert_eq!(
            applied.outcome,
            Some(MixedApplyOutcome::Applied(vec!["base/tree".into()]))
        );
        assert_eq!(fs::read_to_string(target.join("data")).unwrap(), "fixture");
        assert!(target.join("empty").is_dir());
        #[cfg(unix)]
        {
            assert_eq!(
                fs::metadata(target.join("data"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
            assert_eq!(
                fs::metadata(&target).unwrap().permissions().mode() & 0o777,
                0o700
            );
            assert_eq!(
                fs::metadata(&file).unwrap().permissions().mode() & 0o777,
                0o755
            );
        }
        let noop = apply_fixture(&fixture, true, &mut issues).unwrap();
        assert_eq!(noop.plan.resource_actions()[0].kind(), ActionKind::Noop);

        fs::remove_file(&file).unwrap();
        fs::write(source.join("new"), "changed").unwrap();
        let replaced = apply_fixture(&fixture, true, &mut issues).unwrap();
        assert_eq!(
            replaced.plan.resource_actions()[0].kind(),
            ActionKind::ReplaceDirectoryCopy
        );
        assert_eq!(fs::read_to_string(target.join("new")).unwrap(), "changed");
        assert!(!target.join("data").exists());
        assert_eq!(fs::read_dir(&home).unwrap().count(), 1);

        fixture.profile(false);
        write_environment(&fixture, " {}\n");
        fs::rename(fixture.0.join("store"), fixture.0.join("former-store")).unwrap();
        let withdrawn = apply_fixture(&fixture, true, &mut issues).unwrap();
        assert_eq!(
            withdrawn.plan.resource_actions()[0].kind(),
            ActionKind::RemoveDirectoryCopy
        );
        assert!(
            TaskStateDocument::load_directory_copy(&state_dir)
                .unwrap()
                .directory_copy_known()
                .unwrap()
                .is_empty()
        );
        assert_eq!(fs::read_dir(&home).unwrap().count(), 0);
        assert!(issues.is_empty(), "{issues:?}");
    }

    #[test]
    fn directory_copy_forget_missing_requires_proof_for_an_unused_configured_store() {
        use crate::application::task_backend::MixedApplyOutcome;
        use crate::state::task_document::TaskStateDocument;

        let fixture = Fixture::new();
        write_environment(&fixture, MAIN);
        let mut issues = Vec::new();
        apply_fixture(&fixture, true, &mut issues).unwrap();
        let context = fixture.context();
        let state_dir = context.state_directory();
        let before = TaskStateDocument::load_directory_copy(state_dir)
            .unwrap()
            .snapshot_bytes()
            .unwrap();
        let moved = fixture.0.join("preserved-target");
        fs::rename(fixture.0.join("home/target"), &moved).unwrap();
        fs::rename(fixture.0.join("store"), fixture.0.join("former-store")).unwrap();
        fixture.profile(false);

        let blocked = apply_fixture(&fixture, true, &mut issues).unwrap();
        assert!(matches!(
            blocked.plan.diagnostics(),
            [Diagnostic::DirectoryCopyBlocked {
                reason: DirectoryCopyBlockReason::DisjointnessUnavailable(_),
                ..
            }]
        ));
        assert_eq!(blocked.outcome, None);
        assert_eq!(
            TaskStateDocument::load_directory_copy(state_dir)
                .unwrap()
                .snapshot_bytes()
                .unwrap(),
            before
        );
        assert_eq!(fs::read_dir(fixture.0.join("home")).unwrap().count(), 0);

        write_environment(&fixture, " {}\n");
        let forgotten = apply_fixture(&fixture, true, &mut issues).unwrap();
        assert_eq!(
            forgotten.plan.resource_actions()[0].kind(),
            ActionKind::ForgetMissing
        );
        assert_eq!(
            forgotten.outcome,
            Some(MixedApplyOutcome::Applied(vec!["base/tree".into()]))
        );
        let state = TaskStateDocument::load_directory_copy(state_dir).unwrap();
        assert!(state.operation().is_none());
        assert!(state.directory_copy_known().unwrap().is_empty());
        assert_eq!(fs::read_to_string(moved.join("data")).unwrap(), "fixture");
        assert_eq!(fs::read_dir(fixture.0.join("home")).unwrap().count(), 0);
    }

    #[test]
    fn directory_copy_reopen_preserves_armed_temporary_then_recovers_absence_without_current_source()
     {
        use crate::application::apply::CandidateFileApplyError;
        use crate::application::task_backend::TaskApplyPreparationError;
        use crate::state::directory_copy::DirectoryCopyTransition as Transition;
        use crate::state::task_document::{TaskLockedDocument, TaskStateDocument};

        let fixture = Fixture::new();
        write_environment(&fixture, MAIN);
        let candidate = fixture.candidate(MAIN);
        let planned = plan(&candidate, &[]);
        let temporaries = reserve_tree_temporaries(&planned.plan).unwrap();
        let temporary = temporaries.get("base/tree").unwrap().path.clone();
        let (operation, _) = planned
            .prepare_operation(
                "interrupted".into(),
                candidate.desired_hash().unwrap().as_str().into(),
                &KnownState::empty(),
                BTreeMap::new(),
                temporaries,
            )
            .unwrap();
        let state_dir = fixture.context().state_directory().clone();
        let mut locked = TaskLockedDocument::open_directory_copy(state_dir.clone()).unwrap();
        locked.begin_directory_copy_operation(operation).unwrap();
        locked
            .record_directory_copy_progress("base/tree", Transition::Running)
            .unwrap();
        fs::create_dir(temporary.as_path()).unwrap();
        fs::write(temporary.as_path().join("data"), "fixture").unwrap();
        locked
            .record_directory_copy_progress("base/tree", Transition::Staged)
            .unwrap();
        locked
            .record_directory_copy_progress("base/tree", Transition::ArmGuard)
            .unwrap();
        drop(locked);

        fs::remove_file(fixture.0.join("store/source/data")).unwrap();
        fs::remove_dir(fixture.0.join("store/source")).unwrap();
        let mut issues = Vec::new();
        assert!(matches!(
            apply_fixture(&fixture, true, &mut issues),
            Err(CandidateFileApplyError::Preparation(
                TaskApplyPreparationError::Unresolved(_)
            ))
        ));
        assert_eq!(
            fs::read_to_string(temporary.as_path().join("data")).unwrap(),
            "fixture"
        );
        assert!(
            issues
                .iter()
                .any(|issue| issue.contains("clear cleanup guard")),
            "{issues:?}"
        );

        fs::rename(temporary.as_path(), fixture.0.join("preserved-temporary")).unwrap();
        assert!(matches!(
            apply_fixture(&fixture, true, &mut issues),
            Err(CandidateFileApplyError::Input(_))
        ));
        let durable = TaskStateDocument::load_directory_copy(&state_dir).unwrap();
        assert!(durable.operation().is_none());
        assert!(durable.directory_copy_known().unwrap().is_empty());
        assert!(!fixture.0.join("home/target").exists());
        assert_eq!(
            fs::read_to_string(fixture.0.join("preserved-temporary/data")).unwrap(),
            "fixture"
        );
    }

    #[test]
    fn directory_copy_stale_recovery_classifies_presence_and_durable_absence() {
        use crate::state::directory_copy::DirectoryCopyTransition as Transition;
        use crate::state::operation::ActionStatus;
        use crate::state::task_document::TaskLockedDocument;

        enum TargetAfter {
            Unchanged,
            PresentFile,
            Missing,
            UnsafeParent,
        }

        for (forget, removal_started, after, expected) in [
            (false, false, TargetAfter::Unchanged, ActionStatus::Failed),
            (false, false, TargetAfter::Missing, ActionStatus::Uncertain),
            (false, true, TargetAfter::Missing, ActionStatus::Succeeded),
            (
                false,
                true,
                TargetAfter::UnsafeParent,
                ActionStatus::Uncertain,
            ),
            (true, false, TargetAfter::Missing, ActionStatus::Succeeded),
            (true, false, TargetAfter::PresentFile, ActionStatus::Failed),
            (
                true,
                false,
                TargetAfter::UnsafeParent,
                ActionStatus::Uncertain,
            ),
        ] {
            let fixture = Fixture::new();
            write_environment(&fixture, MAIN);
            let profile = fixture.0.join("profiles/base.yaml");
            let profile_text = fs::read_to_string(&profile).unwrap();
            fs::write(
                &profile,
                profile_text.replace("~/target", "~/managed/target"),
            )
            .unwrap();
            let parent = fixture.0.join("home/managed");
            let target = parent.join("target");
            let original = fixture.0.join("operator-held-target");
            fs::create_dir(&parent).unwrap();
            apply_fixture(&fixture, true, &mut Vec::new()).unwrap();
            assert!(target.is_dir());
            if forget {
                fs::rename(&target, &original).unwrap();
            }
            fixture.profile(false);
            write_environment(&fixture, " {}\n");

            let context = fixture.context();
            let state_directory = context.state_directory();
            let mut locked =
                TaskLockedDocument::open_directory_copy(state_directory.clone()).unwrap();
            let before = locked.document().directory_copy_known().unwrap();
            let files = locked.document().file_known().unwrap();
            let candidate = fixture.candidate(" {}\n");
            let planned = plan(&candidate, &before);
            assert_eq!(
                planned.plan.resource_actions()[0].kind(),
                if forget {
                    ActionKind::ForgetMissing
                } else {
                    ActionKind::RemoveDirectoryCopy
                },
            );
            let (operation, _) = planned
                .prepare_operation(
                    "interrupted-stale-tree".into(),
                    candidate.desired_hash().unwrap().as_str().into(),
                    &files,
                    BTreeMap::new(),
                    BTreeMap::new(),
                )
                .unwrap();
            locked.begin_directory_copy_operation(operation).unwrap();
            locked
                .record_directory_copy_progress("base/tree", Transition::Running)
                .unwrap();
            if removal_started {
                locked
                    .record_directory_copy_progress("base/tree", Transition::RemovalStarted)
                    .unwrap();
            }
            match after {
                TargetAfter::Unchanged => {}
                TargetAfter::PresentFile => fs::write(&target, "unmanaged").unwrap(),
                TargetAfter::Missing if !forget => fs::rename(&target, &original).unwrap(),
                TargetAfter::Missing => {}
                TargetAfter::UnsafeParent => {
                    fs::rename(&parent, fixture.0.join("operator-held-parent")).unwrap();
                    fs::write(&parent, "not a directory").unwrap();
                }
            }
            fs::rename(
                fixture.0.join("store"),
                fixture.0.join("operator-held-store"),
            )
            .unwrap();
            drop(locked);

            let mut locked =
                TaskLockedDocument::open_directory_copy(state_directory.clone()).unwrap();
            let recovered = recover_tree(
                &mut locked,
                "base/tree",
                context.home_directory().as_path(),
                None,
                || panic!("stale recovery has no temporary"),
            )
            .unwrap();
            assert_eq!(recovered.status, expected, "{:?}", recovered.issue);
            assert!(!recovered.temporary_cleaned);
            assert_eq!(
                locked.document().directory_copy_known().unwrap(),
                if expected == ActionStatus::Succeeded {
                    Vec::new()
                } else {
                    before
                },
            );
            match after {
                TargetAfter::Unchanged => {
                    assert_eq!(fs::read_to_string(target.join("data")).unwrap(), "fixture")
                }
                TargetAfter::PresentFile => {
                    assert_eq!(fs::read_to_string(&target).unwrap(), "unmanaged")
                }
                TargetAfter::Missing => assert!(!target.exists()),
                TargetAfter::UnsafeParent => {
                    assert_eq!(fs::read_to_string(&parent).unwrap(), "not a directory")
                }
            }
        }
    }

    #[test]
    fn directory_copy_replacement_recovery_respects_publication_provenance() {
        use crate::application::apply::{CandidateFileApplyError, apply_directory_copy_candidate};
        use crate::application::queries::DeclarationRequest;
        use crate::application::task_backend::TaskApplyPreparationError;
        use crate::state::directory_copy::DirectoryCopyTransition as Transition;
        use crate::state::repository::{
            MigrationPublicationFault, fail_migration_publication_at_for_test,
        };
        use crate::state::task_document::{TaskLockedDocument, TaskStateDocument};
        use crate::state::task_record::TaskActionStatusRecord;

        for (identical, verified) in [(true, false), (false, false), (false, true)] {
            let fixture = Fixture::new();
            write_environment(&fixture, MAIN);
            let mut issues = Vec::new();
            apply_fixture(&fixture, true, &mut issues).unwrap();
            let context = fixture.context();
            let state_dir = context.state_directory();
            let mut locked = TaskLockedDocument::open_directory_copy(state_dir.clone()).unwrap();
            let before = locked.document().directory_copy_known().unwrap();
            let files = locked.document().file_known().unwrap();
            let new_source = fixture.0.join("store/revised");
            fs::create_dir(&new_source).unwrap();
            fs::write(
                new_source.join("data"),
                if identical { "fixture" } else { "updated" },
            )
            .unwrap();
            let profile = fixture.0.join("profiles/base.yaml");
            let revised = fs::read_to_string(&profile)
                .unwrap()
                .replace("path: source", "path: revised");
            fs::write(profile, revised).unwrap();
            let candidate = fixture.candidate(MAIN);
            let planned = plan_candidate::<ResolverError>(&candidate, &files, &before, &[], || {
                Ok((
                    ActualState::default(),
                    ActualDirectoryLinkState::default(),
                    TaskActualState::default(),
                ))
            })
            .unwrap();
            assert_eq!(
                planned.plan.resource_actions()[0].kind(),
                ActionKind::ReplaceDirectoryCopy
            );
            let temporaries = reserve_tree_temporaries(&planned.plan).unwrap();
            let temporary = temporaries["base/tree"].path.clone();
            let (operation, _) = planned
                .prepare_operation(
                    "interrupted-replacement".into(),
                    candidate.desired_hash().unwrap().as_str().into(),
                    &files,
                    BTreeMap::new(),
                    temporaries,
                )
                .unwrap();
            let recorded = operation
                .directory_copy_action("base/tree")
                .unwrap()
                .unwrap();
            let final_effect = recorded.final_effect().unwrap().clone();
            locked.begin_directory_copy_operation(operation).unwrap();
            locked
                .record_directory_copy_progress("base/tree", Transition::Running)
                .unwrap();
            fs::create_dir(temporary.as_path()).unwrap();
            fs::copy(new_source.join("data"), temporary.as_path().join("data")).unwrap();
            for transition in [
                Transition::Staged,
                Transition::RemovalStarted,
                Transition::PublicationAttempted,
            ] {
                locked
                    .record_directory_copy_progress("base/tree", transition)
                    .unwrap();
            }
            let target = fixture.0.join("home/target");
            if verified {
                fs::rename(&target, fixture.0.join("preserved-old")).unwrap();
                fs::rename(temporary.as_path(), &target).unwrap();
                locked
                    .record_directory_copy_progress("base/tree", Transition::ArmGuard)
                    .unwrap();
                locked
                    .record_directory_copy_progress("base/tree", Transition::PublicationVerified)
                    .unwrap();
            }
            drop(locked);
            fs::rename(&new_source, fixture.0.join("unavailable-source")).unwrap();
            if identical {
                assert!(matches!(
                    apply_fixture(&fixture, true, &mut issues),
                    Err(CandidateFileApplyError::Preparation(
                        TaskApplyPreparationError::Unresolved(_)
                    ))
                ));
                assert!(temporary.as_path().is_dir());
                assert!(target.is_dir());
                fs::rename(&target, fixture.0.join("preserved-old")).unwrap();
            }
            if !identical && !verified {
                let request = DeclarationRequest {
                    context: fixture.context(),
                    root: None,
                };
                let _fault =
                    fail_migration_publication_at_for_test(MigrationPublicationFault::Replace);
                let mut reported_cleanup = false;
                let result = apply_directory_copy_candidate(
                    &request,
                    |_, _| panic!("failed recovery must stop before a new confirmation"),
                    &mut |report| {
                        assert_eq!(report.operation_id, "interrupted-replacement");
                        assert_eq!(report.effects.len(), 1);
                        let effect = &report.effects[0];
                        assert_eq!(effect.from, TaskActionStatusRecord::Running);
                        assert_eq!(effect.to, TaskActionStatusRecord::Running);
                        reported_cleanup = effect.temporary_cleaned;
                    },
                    &mut |issue| panic!("{issue:?}"),
                    &mut |issue| panic!("{issue}"),
                );
                assert!(matches!(
                    result,
                    Err(CandidateFileApplyError::Preparation(
                        TaskApplyPreparationError::Recovery(_)
                    ))
                ));
                assert!(reported_cleanup);
                assert!(!temporary.as_path().exists());
                assert_eq!(
                    TaskStateDocument::load_directory_copy(state_dir)
                        .unwrap()
                        .directory_copy_known()
                        .unwrap(),
                    before
                );
            }
            assert!(matches!(
                apply_fixture(&fixture, true, &mut issues),
                Err(CandidateFileApplyError::Input(_))
            ));
            let durable = TaskStateDocument::load_directory_copy(state_dir).unwrap();
            assert!(durable.operation().is_none());
            assert!(!temporary.as_path().exists());
            if verified {
                assert_eq!(durable.directory_copy_known().unwrap(), [final_effect]);
                assert_eq!(fs::read_to_string(target.join("data")).unwrap(), "updated");
            } else {
                assert_eq!(durable.directory_copy_known().unwrap(), before);
                assert_eq!(target.is_dir(), !identical);
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn directory_copy_replacement_persists_blocked_on_equivalent_stage_substitution() {
        use crate::application::task_backend::MixedApplyOutcome;
        use crate::state::directory_copy::TemporaryCleanupGuard;
        use crate::state::operation::ActionStatus;
        use crate::state::task_document::TaskStateDocument;
        use crate::test_support::{ExecutionBoundary, on_execution_boundary};

        let fixture = Fixture::new();
        write_environment(&fixture, MAIN);
        let mut issues = Vec::new();
        apply_fixture(&fixture, true, &mut issues).unwrap();
        fs::write(fixture.0.join("store/source/data"), "replacement").unwrap();
        let home = fixture.0.join("home");
        let moved = fixture.0.join("preserved-stage");
        let _hook = on_execution_boundary(ExecutionBoundary::BeforeDirectoryRemoval, {
            let home = home.clone();
            let moved = moved.clone();
            move || {
                let staged = fs::read_dir(&home)?
                    .find_map(|entry| {
                        let entry = entry.unwrap();
                        entry
                            .file_name()
                            .to_str()
                            .unwrap()
                            .starts_with(".loadout-tree-")
                            .then(|| entry.path())
                    })
                    .unwrap();
                fs::rename(&staged, &moved)?;
                fs::create_dir(&staged)?;
                fs::write(staged.join("data"), "replacement")
            }
        });
        let result = apply_fixture(&fixture, true, &mut issues).unwrap();
        assert_eq!(
            result.outcome,
            Some(MixedApplyOutcome::Uncertain(Vec::new()))
        );
        let state =
            TaskStateDocument::load_directory_copy(fixture.context().state_directory()).unwrap();
        let action = state
            .operation()
            .unwrap()
            .directory_copy_action("base/tree")
            .unwrap()
            .unwrap();
        assert_eq!(action.status(), ActionStatus::Uncertain);
        assert_eq!(
            action.progress().temporary_cleanup_guard,
            Some(TemporaryCleanupGuard::Blocked)
        );
        assert!(!action.progress().publication_attempted);
        assert_eq!(
            fs::read_to_string(home.join("target/data")).unwrap(),
            "fixture"
        );
        assert_eq!(
            fs::read_to_string(action.temporary().unwrap().path.as_path().join("data")).unwrap(),
            "replacement"
        );
        assert_eq!(
            fs::read_to_string(moved.join("data")).unwrap(),
            "replacement"
        );
        assert!(
            issues.iter().any(|issue| issue.contains("different entry")),
            "{issues:?}"
        );
    }

    #[test]
    fn directory_copy_replacement_preserves_old_target_when_disjointness_check_changes_staging() {
        use crate::application::task_backend::MixedApplyOutcome;
        use crate::state::operation::ActionStatus;
        use crate::state::task_document::TaskStateDocument;
        use crate::test_support::{ExecutionBoundary, on_execution_boundary};

        let fixture = Fixture::new();
        write_environment(&fixture, MAIN);
        let mut issues = Vec::new();
        apply_fixture(&fixture, true, &mut issues).unwrap();
        let context = fixture.context();
        let state_directory = context.state_directory();
        let before = TaskStateDocument::load_directory_copy(state_directory).unwrap();
        let home = fixture.0.join("home");
        fs::write(fixture.0.join("store/source/data"), "replacement").unwrap();

        let _hook = on_execution_boundary(ExecutionBoundary::AfterRemovalDisjointnessCheck, {
            let home = home.clone();
            move || {
                let temporary = fs::read_dir(&home)?
                    .find_map(|entry| {
                        let entry = entry.unwrap();
                        (entry.file_name() != "target").then(|| entry.path())
                    })
                    .expect("replacement temporary must exist alongside the old Target");
                fs::write(temporary.join("data"), "operator bytes")
            }
        });
        let result = apply_fixture(&fixture, true, &mut issues).unwrap();
        assert_eq!(
            result.outcome,
            Some(MixedApplyOutcome::Uncertain(Vec::new()))
        );
        assert_eq!(
            fs::read_to_string(home.join("target/data")).unwrap(),
            "fixture"
        );

        let state = TaskStateDocument::load_directory_copy(state_directory).unwrap();
        let action = state
            .operation()
            .unwrap()
            .directory_copy_action("base/tree")
            .unwrap()
            .unwrap();
        assert_eq!(action.status(), ActionStatus::Uncertain);
        assert!(action.progress().removal_started);
        assert!(!action.progress().publication_attempted);
        let temporary = action.temporary().unwrap().path.as_path();
        assert_eq!(
            fs::read_to_string(temporary.join("data")).unwrap(),
            "operator bytes"
        );
        assert_eq!(
            state.directory_copy_known().unwrap(),
            before.directory_copy_known().unwrap()
        );
        assert_eq!(state.topology().unwrap(), before.topology().unwrap());
        assert!(
            issues
                .iter()
                .any(|issue| issue.contains("whole-tree fingerprint changed")),
            "{issues:?}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn directory_copy_apply_rechecks_rebound_claims_at_tree_mutation_boundaries() {
        use crate::application::task_backend::MixedApplyOutcome;
        use crate::state::directory_copy::TemporaryCleanupGuard;
        use crate::state::task_document::TaskStateDocument;
        use crate::test_support::{ExecutionBoundary, on_execution_boundary_after};
        use std::os::unix::fs::symlink;

        for (boundary, skipped_checks) in [
            (ExecutionBoundary::BeforeTreeStagingRecheck, 0),
            (ExecutionBoundary::AfterTemporaryCreation, 0),
            (ExecutionBoundary::BeforeTreeRemovalRecheck, 0),
            (ExecutionBoundary::BeforeTreeRemovalRecheck, 1),
            (ExecutionBoundary::BeforeTreePublicationRecheck, 0),
        ] {
            for protected in [false, true] {
                let fixture = Fixture::new();
                let home = fixture.0.join("home");
                let target = home.join("target");
                let competing = home.join("competing");
                let protected_store = fixture.0.join("protected");
                let safe_store = fixture.0.join("safe-store");
                fs::create_dir(&competing).unwrap();
                fs::create_dir(&safe_store).unwrap();
                fs::create_dir(fixture.0.join("store/other")).unwrap();
                fs::write(fixture.0.join("store/other/data"), "other bytes").unwrap();
                fs::write(fixture.0.join("store/source/later"), "keep last").unwrap();
                symlink(&safe_store, &protected_store).unwrap();
                write_environment(
                    &fixture,
                    &format!(
                        "{MAIN}  extra: {{ type: local, properties: {{ path: protected }} }}\n"
                    ),
                );
                let profile = fixture.0.join("profiles/base.yaml");
                let declarations = fs::read_to_string(&profile).unwrap();
                fs::write(
                    &profile,
                    format!(
                        "{declarations}\n  other:\n    type: file\n    properties: {{ kind: directory, operation: copy, source: {{ store: main, path: other }}, target: ~/competing/other }}\n"
                    ),
                )
                .unwrap();
                let context = fixture.context();
                let state_dir = context.state_directory();
                let mut issues = Vec::new();
                assert!(matches!(
                    apply_fixture(&fixture, true, &mut issues).unwrap().outcome,
                    Some(MixedApplyOutcome::Applied(_))
                ));
                let before = TaskStateDocument::load_directory_copy(state_dir).unwrap();
                fs::write(fixture.0.join("store/source/data"), "replacement").unwrap();

                let moved = home.join("moved-competing");
                let rebind = || {
                    let home = home.clone();
                    let competing = competing.clone();
                    let moved = moved.clone();
                    let protected_store = protected_store.clone();
                    move || {
                        if protected {
                            fs::remove_file(&protected_store)?;
                            symlink(&home, protected_store)
                        } else {
                            fs::rename(&competing, moved)?;
                            symlink(&home, competing)
                        }
                    }
                };
                let restore = || {
                    if protected {
                        fs::remove_file(&protected_store).unwrap();
                        symlink(&safe_store, &protected_store).unwrap();
                    } else {
                        fs::remove_file(&competing).unwrap();
                        fs::rename(&moved, &competing).unwrap();
                    }
                };
                {
                    let _hook = on_execution_boundary_after(boundary, skipped_checks, rebind());
                    let result = apply_fixture(&fixture, true, &mut issues).unwrap();
                    assert!(
                        matches!(
                            result.outcome,
                            Some(MixedApplyOutcome::Failed(_) | MixedApplyOutcome::Uncertain(_))
                        ),
                        "{boundary:?}: {issues:?}"
                    );
                }
                let stopped = TaskStateDocument::load_directory_copy(state_dir).unwrap();
                assert_eq!(
                    stopped.directory_copy_known().unwrap(),
                    before.directory_copy_known().unwrap(),
                    "{boundary:?}"
                );
                assert_eq!(stopped.topology().unwrap(), before.topology().unwrap());
                let kind = if protected {
                    "(Overlap)"
                } else {
                    "(Unavailable)"
                };
                assert!(
                    issues
                        .iter()
                        .any(|issue| issue.contains("disjoint from") && issue.contains(kind)),
                    "{boundary:?}: {issues:?}"
                );
                restore();

                let temporaries = || {
                    fs::read_dir(&home)
                        .unwrap()
                        .map(|entry| entry.unwrap().path())
                        .filter(|path| {
                            path.file_name()
                                .unwrap()
                                .to_string_lossy()
                                .starts_with(".loadout-tree-")
                        })
                        .collect::<Vec<_>>()
                };
                match boundary {
                    ExecutionBoundary::BeforeTreeStagingRecheck => {
                        assert!(temporaries().is_empty());
                        assert_eq!(fs::read_to_string(target.join("data")).unwrap(), "fixture");
                    }
                    ExecutionBoundary::AfterTemporaryCreation => {
                        let [temporary] = &temporaries()[..] else {
                            panic!("expected incomplete temporary");
                        };
                        assert_eq!(fs::read_dir(temporary).unwrap().count(), 0);
                        assert_eq!(fs::read_to_string(target.join("data")).unwrap(), "fixture");
                        // Recovery cannot authorize removal before durable staging.
                        fs::remove_dir(temporary).unwrap();
                    }
                    ExecutionBoundary::BeforeTreeRemovalRecheck => {
                        if skipped_checks == 0 {
                            assert_eq!(fs::read_to_string(target.join("data")).unwrap(), "fixture");
                        } else {
                            assert!(!target.join("data").exists());
                            assert_eq!(
                                fs::read_to_string(target.join("later")).unwrap(),
                                "keep last"
                            );
                            let result = apply_fixture(&fixture, true, &mut issues);
                            assert!(matches!(
                                result,
                                Err(crate::application::apply::CandidateFileApplyError::Preparation(
                                    crate::application::task_backend::TaskApplyPreparationError::Unresolved(_)
                                ))
                            ));
                            let held_old = fixture.0.join("held-old-target");
                            fs::rename(&target, &held_old).unwrap();
                            assert_eq!(
                                fs::read_to_string(held_old.join("later")).unwrap(),
                                "keep last"
                            );
                        }
                    }
                    ExecutionBoundary::BeforeTreePublicationRecheck => {
                        assert!(!target.exists());
                        let [temporary] = &temporaries()[..] else {
                            panic!("expected durable temporary");
                        };
                        assert_eq!(
                            fs::read_to_string(temporary.join("data")).unwrap(),
                            "replacement"
                        );
                    }
                    _ => unreachable!(),
                }
                if let Some(action) = stopped.operation().map(|operation| {
                    operation
                        .directory_copy_action("base/tree")
                        .unwrap()
                        .unwrap()
                }) && action.progress().temporary_cleanup_guard
                    == Some(TemporaryCleanupGuard::Checking)
                {
                    let [temporary] = &temporaries()[..] else {
                        panic!("expected preserved durable temporary");
                    };
                    let result = apply_fixture(&fixture, true, &mut issues);
                    assert!(matches!(
                        result,
                        Err(crate::application::apply::CandidateFileApplyError::Preparation(
                            crate::application::task_backend::TaskApplyPreparationError::Unresolved(_)
                        ))
                    ));
                    let held = fixture.0.join("held-temporary");
                    fs::rename(temporary, &held).unwrap();
                    assert_eq!(
                        fs::read_to_string(held.join("data")).unwrap(),
                        "replacement"
                    );
                }
                let retry = apply_fixture(&fixture, true, &mut issues);
                assert!(
                    matches!(
                        retry.as_ref().map(|report| &report.outcome),
                        Ok(Some(MixedApplyOutcome::Applied(_)))
                    ),
                    "{boundary:?}: {:?}, {issues:?}",
                    retry.err()
                );
                assert!(temporaries().is_empty());
                assert_eq!(
                    fs::read_to_string(target.join("data")).unwrap(),
                    "replacement"
                );
                assert_eq!(
                    fs::read_to_string(competing.join("other/data")).unwrap(),
                    "other bytes"
                );
            }
        }
    }

    #[test]
    fn directory_copy_withdrawal_sync_failure_retries_without_removing_any_entry() {
        use crate::application::apply::CandidateFileApplyError;
        use crate::application::task_backend::TaskApplyPreparationError;
        use crate::state::directory_copy::DirectoryCopyTransition as Transition;
        use crate::state::task_document::{TaskLockedDocument, TaskStateDocument};
        use crate::test_support::{ExecutionBoundary, on_execution_boundary};

        let fixture = Fixture::new();
        write_environment(&fixture, MAIN);
        let mut issues = Vec::new();
        apply_fixture(&fixture, true, &mut issues).unwrap();
        fixture.profile(false);
        write_environment(&fixture, " {}\n");
        let context = fixture.context();
        let state_dir = context.state_directory();
        let mut locked = TaskLockedDocument::open_directory_copy(state_dir.clone()).unwrap();
        let before = locked.document().directory_copy_known().unwrap();
        let files = locked.document().file_known().unwrap();
        let candidate = fixture.candidate(" {}\n");
        let planned = plan_candidate::<ResolverError>(&candidate, &files, &before, &[], || {
            Ok((
                ActualState::default(),
                ActualDirectoryLinkState::default(),
                TaskActualState::default(),
            ))
        })
        .unwrap();
        let (operation, _) = planned
            .prepare_operation(
                "interrupted-withdrawal".into(),
                candidate.desired_hash().unwrap().as_str().into(),
                &files,
                BTreeMap::new(),
                BTreeMap::new(),
            )
            .unwrap();
        locked.begin_directory_copy_operation(operation).unwrap();
        locked
            .record_directory_copy_progress("base/tree", Transition::Running)
            .unwrap();
        locked
            .record_directory_copy_progress("base/tree", Transition::RemovalStarted)
            .unwrap();
        let moved = fixture.0.join("preserved-target");
        fs::rename(fixture.0.join("home/target"), &moved).unwrap();
        drop(locked);
        fs::rename(fixture.0.join("store"), fixture.0.join("former-store")).unwrap();

        {
            let _hook = on_execution_boundary(ExecutionBoundary::BeforeDirectorySync, || {
                Err(std::io::Error::other(
                    "injected withdrawal parent sync failure",
                ))
            });
            assert!(matches!(
                apply_fixture(&fixture, true, &mut issues),
                Err(CandidateFileApplyError::Preparation(
                    TaskApplyPreparationError::Unresolved(_)
                ))
            ));
        }
        assert_eq!(
            TaskStateDocument::load_directory_copy(state_dir)
                .unwrap()
                .directory_copy_known()
                .unwrap(),
            before
        );
        assert!(
            issues
                .iter()
                .any(|issue| issue.contains("injected withdrawal parent sync failure")),
            "{issues:?}"
        );

        apply_fixture(&fixture, false, &mut issues).unwrap();
        let durable = TaskStateDocument::load_directory_copy(state_dir).unwrap();
        assert!(durable.operation().is_none());
        assert!(durable.directory_copy_known().unwrap().is_empty());
        assert_eq!(fs::read_to_string(moved.join("data")).unwrap(), "fixture");
        assert_eq!(fs::read_dir(fixture.0.join("home")).unwrap().count(), 0);
    }

    #[test]
    #[cfg_attr(
        target_os = "linux",
        ignore = "run in a private mount namespace with disposable mount capability"
    )]
    fn native_directory_copy_recovery_rejects_ancestor_rebind_after_sync() {
        use crate::application::apply::CandidateFileApplyError;
        use crate::application::task_backend::TaskApplyPreparationError;
        use crate::filesystem::EntryIdentity;
        use crate::state::directory_copy::DirectoryCopyTransition as Transition;
        use crate::state::operation::ActionStatus;
        use crate::state::task_document::{TaskLockedDocument, TaskStateDocument};
        use crate::test_support::{ExecutionBoundary, on_execution_boundary};
        use std::io;
        use std::process::Command;

        for withdraw in [true, false] {
            let fixture = Fixture::new();
            write_environment(&fixture, MAIN);
            let ancestor = fixture.0.join("home").join("ancestor");
            let parent = ancestor.join("parent");
            fs::create_dir_all(&parent).unwrap();
            let profile = fixture.0.join("profiles/base.yaml");
            let content = fs::read_to_string(&profile).unwrap();
            fs::write(
                profile,
                content.replace("~/target", "~/ancestor/parent/target"),
            )
            .unwrap();
            let target = parent.join("target");
            let mut issues = Vec::new();
            if withdraw {
                apply_fixture(&fixture, true, &mut issues).unwrap();
                fixture.profile(false);
            }

            let context = fixture.context();
            let state_dir = context.state_directory();
            let mut locked = TaskLockedDocument::open_directory_copy(state_dir.clone()).unwrap();
            let before = locked.document().directory_copy_known().unwrap();
            let topology = locked.document().topology().unwrap();
            let files = locked.document().file_known().unwrap();
            let candidate = fixture.candidate(MAIN);
            let planned = plan_candidate::<ResolverError>(&candidate, &files, &before, &[], || {
                Ok((
                    ActualState::default(),
                    ActualDirectoryLinkState::default(),
                    TaskActualState::default(),
                ))
            })
            .unwrap();
            let temporaries = reserve_tree_temporaries(&planned.plan).unwrap();
            let (recorded_path, checkpoint) = if withdraw {
                (target.clone(), Transition::RemovalStarted)
            } else {
                let temporary = temporaries["base/tree"].path.as_path().to_owned();
                fs::create_dir(&temporary).unwrap();
                fs::write(temporary.join("data"), "fixture").unwrap();
                (temporary, Transition::Staged)
            };
            let preserved = fixture.0.join("preserved");
            fs::rename(&recorded_path, &preserved).unwrap();
            let (operation, _) = planned
                .prepare_operation(
                    "interrupted-directory-copy".into(),
                    candidate.desired_hash().unwrap().as_str().into(),
                    &files,
                    BTreeMap::new(),
                    temporaries,
                )
                .unwrap();
            locked.begin_directory_copy_operation(operation).unwrap();
            locked
                .record_directory_copy_progress("base/tree", Transition::Running)
                .unwrap();
            locked
                .record_directory_copy_progress("base/tree", checkpoint)
                .unwrap();
            drop(locked);

            let identity = EntryIdentity::from_path(&parent).unwrap();
            #[cfg(windows)]
            let moved = fixture.0.join("moved-ancestor");
            let result = {
                let ancestor = ancestor.clone();
                let absent = recorded_path.clone();
                #[cfg(windows)]
                let moved = moved.clone();
                let _hook = on_execution_boundary(
                    ExecutionBoundary::AfterRecoverySync,
                    move || {
                        #[cfg(target_os = "linux")]
                        let status = Command::new("mount")
                            .arg("--bind")
                            .arg(&ancestor)
                            .arg(&ancestor)
                            .status()?;
                        #[cfg(windows)]
                        let status = {
                            fs::rename(&ancestor, &moved)?;
                            Command::new("cmd.exe")
                                .current_dir(ancestor.parent().unwrap())
                                .args([
                                    "/d",
                                    "/c",
                                    "mklink",
                                    "/J",
                                    "ancestor",
                                    r"..\moved-ancestor",
                                ])
                                .status()?
                        };
                        if !status.success() {
                            return Err(io::Error::other(format!(
                                "ancestor fixture setup failed: {status}"
                            )));
                        }
                        if EntryIdentity::from_path(&parent)? != identity
                            || !matches!(fs::symlink_metadata(&absent), Err(error) if error.kind() == io::ErrorKind::NotFound)
                        {
                            return Err(io::Error::other(
                                "endpoint-only lookup must see the original parent and missing entry",
                            ));
                        }
                        Ok(())
                    },
                );
                apply_fixture(&fixture, false, &mut issues)
            };
            #[cfg(target_os = "linux")]
            assert!(
                Command::new("umount")
                    .arg(&ancestor)
                    .status()
                    .unwrap()
                    .success()
            );
            #[cfg(windows)]
            {
                if moved.exists() {
                    if fs::symlink_metadata(&ancestor).is_ok() {
                        fs::remove_dir(&ancestor).unwrap();
                    }
                    fs::rename(&moved, &ancestor).unwrap();
                }
            }
            assert!(
                matches!(
                    result,
                    Err(CandidateFileApplyError::Preparation(
                        TaskApplyPreparationError::Unresolved(_)
                    ))
                ),
                "{result:?}"
            );
            #[cfg(target_os = "linux")]
            let reason = "MountBoundary";
            #[cfg(windows)]
            let reason = "LinkOrReparsePoint";
            assert!(
                issues
                    .iter()
                    .any(|issue| issue.contains(reason)
                        && issue.contains(ancestor.to_str().unwrap())),
                "{issues:?}"
            );
            let state = TaskStateDocument::load_directory_copy(state_dir).unwrap();
            let action = state
                .operation()
                .unwrap()
                .directory_copy_action("base/tree")
                .unwrap()
                .unwrap();
            assert_eq!(action.status(), ActionStatus::Uncertain);
            assert_eq!(state.directory_copy_known().unwrap(), before);
            assert_eq!(state.topology().unwrap(), topology);

            apply_fixture(&fixture, false, &mut issues).unwrap();
            let durable = TaskStateDocument::load_directory_copy(state_dir).unwrap();
            assert!(durable.operation().is_none());
            assert!(durable.directory_copy_known().unwrap().is_empty());
            assert!(!recorded_path.exists());
            assert!(!target.exists());
            assert_eq!(
                fs::read_to_string(preserved.join("data")).unwrap(),
                "fixture"
            );
        }
    }

    fn plan(candidate: &DirectoryCopyCandidate, known: &[KnownDirectoryCopy]) -> CandidatePlan {
        plan_candidate::<ResolverError>(candidate, &KnownState::empty(), known, &[], || {
            Ok((
                ActualState::default(),
                ActualDirectoryLinkState::default(),
                TaskActualState::default(),
            ))
        })
        .unwrap()
    }

    #[test]
    fn directory_copy_candidate_rechecks_fresh_claims_and_exact_temporaries() {
        let fixture = Fixture::new();
        let candidate = fixture.candidate(MAIN);
        let fresh = plan(&candidate, &[]);
        assert!(fresh.plan.is_executable(), "{:?}", fresh.plan.diagnostics());
        assert_eq!(fresh.plan.graph().unwrap().schedule, ["base/tree"]);
        let own_target = fixture.claim("target", FileClaimKind::TreeTemporary);
        assert!(matches!(
            fresh.with_reserved_temporaries(&[], [own_target]),
            Err(TemporaryReservationError::Claim(ClaimIssue {
                kind: ClaimIssueKind::Overlap,
                ..
            }))
        ));
        let temporary = fixture.claim("STAGE", FileClaimKind::TreeTemporary);
        let record_temporary = DirectoryCopyTemporary {
            path: temporary.path.clone(),
            fingerprint: candidate.directory_copies[0]
                .source_tree
                .fingerprint()
                .clone(),
        };
        let prepare = |record_temporary| {
            plan(&candidate, &[]).prepare_operation(
                "operation".into(),
                format!("sha256:{}", "0".repeat(64)),
                &KnownState::empty(),
                BTreeMap::new(),
                BTreeMap::from([("base/tree".into(), record_temporary)]),
            )
        };
        let (operation, claims) = prepare(record_temporary.clone()).unwrap();
        assert!(claims.verify_disjoint(&temporary).is_ok());
        assert_eq!(
            operation
                .directory_copy_action("base/tree")
                .unwrap()
                .unwrap()
                .temporary(),
            Some(&record_temporary),
        );
        let invalid_reservation = DirectoryCopyTemporary {
            path: fixture.claim("target", FileClaimKind::Tree).path,
            ..record_temporary
        };
        assert!(matches!(
            prepare(invalid_reservation),
            Err(TemporaryReservationError::TreeRecord(_))
        ));

        let unexpected = fixture.0.join("home/target");
        fs::create_dir(&unexpected).unwrap();
        fs::write(unexpected.join("data"), "fixture").unwrap();
        let unmanaged = plan(&candidate, &[]);
        assert!(matches!(
            unmanaged.plan.diagnostics(),
            [Diagnostic::DirectoryCopyBlocked {
                reason: DirectoryCopyBlockReason::MatchingUnmanaged(_),
                ..
            }]
        ));
        assert!(unmanaged.plan.resource_actions().is_empty());
        assert!(matches!(
            unmanaged.with_reserved_temporaries(&[], []),
            Err(TemporaryReservationError::BlockedPlan)
        ));
    }

    #[test]
    fn directory_copy_and_task_share_one_candidate_graph() {
        use crate::domain::task::{TaskActual, TaskObservationSource};
        let fixture = Fixture::new();
        let profile = fixture.0.join("profiles/base.yaml");
        let mut yaml = fs::read_to_string(&profile).unwrap();
        yaml.push_str(
            r#"
  before:
    type: task
    depends_on: [tree]
    properties:
      persistent: true
      observe:
        working_directory: '~/'
        run: { process: { executable: example, arguments: [] } }
      apply:
        working_directory: '~/'
        run: { process: { executable: example, arguments: [] } }
"#,
        );
        fs::write(profile, yaml).unwrap();
        let candidate = fixture.candidate(MAIN);
        let mut task_actual = TaskActualState::default();
        task_actual
            .insert(
                FullyQualifiedResourceId::parse("base/before").unwrap(),
                TaskObservationSource::Desired,
                TaskActual::Unsatisfied,
            )
            .unwrap();
        let planned =
            plan_candidate::<ResolverError>(&candidate, &KnownState::empty(), &[], &[], || {
                Ok((
                    ActualState::default(),
                    ActualDirectoryLinkState::default(),
                    task_actual,
                ))
            })
            .unwrap();
        assert!(
            planned.plan.is_executable(),
            "{:?}",
            planned.plan.diagnostics()
        );
        assert_eq!(
            planned.plan.graph().unwrap().schedule,
            ["base/tree", "base/before"]
        );
        assert_eq!(
            planned
                .plan
                .resource_actions()
                .iter()
                .map(PlannedResourceAction::kind)
                .collect::<Vec<_>>(),
            [ActionKind::CreateDirectoryCopy, ActionKind::RunTask]
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn directory_copy_recovery_claims_match_normal_resolution_without_current_file_sources() {
        use crate::application::queries::{DeclarationRequest, QueryError};
        use std::os::unix::fs::PermissionsExt;

        for allow_tasks in [false, true] {
            let fixture = Fixture::new();
            write_environment(&fixture, MAIN);
            let current = fixture.0.join("store/current");
            let profile = fixture.0.join("profiles/base.yaml");
            let mut declarations = fs::read_to_string(&profile).unwrap();
            declarations.push_str(r#"
  current:
    type: file
    properties: { kind: file, operation: copy, source: { store: main, path: current }, target: ~/current }
"#);
            if allow_tasks {
                declarations.push_str(
                    r#"
  job:
    type: task
    properties:
      observe:
        run: { process: { executable: /bin/sh, arguments: [-c, 'touch observe-marker'] } }
        working_directory: ~/
      apply:
        run: { process: { executable: /bin/true, arguments: [] } }
        working_directory: ~/
      persistent: true
"#,
                );
            }
            fs::write(&profile, declarations).unwrap();
            fs::write(&current, "verified file data").unwrap();
            let request = DeclarationRequest {
                context: fixture.context(),
                root: None,
            };
            let fresh = resolve_fresh_candidate(&request, allow_tasks).unwrap();

            let verify_recovery = |unreadable| {
                let result = {
                    let _read_only = crate::test_support::forbid_mutation();
                    let _no_target = crate::test_support::forbid_target_inspection();
                    prepare_recovery(
                        &request,
                        RecoverySnapshot {
                            known: &KnownState::empty(),
                            known_trees: &[],
                            recorded: Vec::new(),
                            recorded_trees: Vec::new(),
                        },
                        allow_tasks,
                    )
                    .unwrap()
                };
                let claims = result.claims.unwrap();
                assert_eq!(claims.files, fresh.claims.files);
                assert_eq!(claims.protected, fresh.claims.protected);
                assert_eq!(result.tasks.variants().len(), usize::from(allow_tasks));
                let resolution = resolve_fresh_candidate(&request, allow_tasks);
                if unreadable {
                    assert!(matches!(resolution,
                        Err(QueryError::Resolution(ResolverError::ReadCopySource { path, source }))
                            if path.as_path() == current && source.kind() == std::io::ErrorKind::PermissionDenied
                    ));
                } else {
                    assert!(matches!(resolution,
                        Err(QueryError::Resolution(ResolverError::SourceVerification { resource_id, .. }))
                            if resource_id.as_str() == "base/current"
                    ));
                }
                assert!(!fixture.0.join("home/observe-marker").exists());
            };
            fs::set_permissions(&current, fs::Permissions::from_mode(0o000)).unwrap();
            if let Err(error) = fs::File::open(&current) {
                assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
                verify_recovery(true);
            }
            fs::rename(&current, fixture.0.join("operator-held-source")).unwrap();
            verify_recovery(false);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn directory_copy_file_recovery_guards_an_existing_effect_temporary() {
        use crate::domain::file_link::ResolvedFileLink;
        use crate::domain::hashes::DesiredHash;
        use crate::domain::known::KnownFileLink;
        use crate::domain::plan::PlannedAction;
        use crate::state::operation::{ActionId, ActionStatus, OperationId, OperationRecord};
        use crate::state::repository::StateRepository;
        let fixture = Fixture::new();
        fs::write(fixture.0.join("environment.yaml"), format!(
            "schema_version: 2\ndefault_profile: base\nprofile_discovery: {{ paths: [profiles] }}\nstores:{MAIN}"
        )).unwrap();
        let context = fixture.context();
        let state_directory = context.state_directory().clone();
        let request = super::super::queries::DeclarationRequest {
            context,
            root: None,
        };
        let source = ResolvedPath::new(fixture.0.join("store/source/data")).unwrap();
        let old_source = ResolvedPath::new(fixture.0.join("store/source/old")).unwrap();
        let target = ResolvedPath::new(fixture.0.join("home/link")).unwrap();
        let temporary = ResolvedPath::new(fixture.0.join("home/target")).unwrap();
        let id = FullyQualifiedResourceId::parse("base/link").unwrap();
        let previous = KnownFileLink::from_resolved(
            &ResolvedFileLink::new(id.clone(), old_source.clone(), target.clone()).unwrap(),
        );
        let current = ResolvedFileLink::new(id, source.clone(), target.clone()).unwrap();
        std::os::unix::fs::symlink(old_source.as_path(), target.as_path()).unwrap();
        std::os::unix::fs::symlink(source.as_path(), temporary.as_path()).unwrap();
        let mut action = RecordedAction::replace_link(
            &PlannedAction::replace_link(current, previous.clone()).unwrap(),
            temporary.clone(),
        )
        .unwrap();
        action.mark_running().unwrap();
        let key = ActionId::parse("a1").unwrap();
        let operation = OperationRecord::from_actions(
            OperationId::parse("existing-operation").unwrap(),
            DesiredHash::parse(format!("sha256:{}", "0".repeat(64))).unwrap(),
            [(key.clone(), action)],
        )
        .unwrap();
        let repository = StateRepository::new(state_directory);
        let mut locked = repository.acquire_exclusive().unwrap();
        locked
            .install_state_for_test(KnownState::new([previous]).unwrap(), operation)
            .unwrap();
        let mut reports = Vec::new();
        assert!(
            super::super::apply::reconcile_candidate_file_operation(
                &request,
                &mut locked,
                &[],
                vec![],
                &mut None,
                Some(&mut reports),
            )
            .unwrap()
        );
        let current = locked
            .state()
            .active_operation()
            .unwrap()
            .action(&key)
            .unwrap();
        assert_eq!(current.status(), ActionStatus::Uncertain);
        assert_eq!(
            reports[0].cleanup_issue.as_ref().unwrap().kind,
            ClaimIssueKind::Overlap
        );
        assert!(
            fs::symlink_metadata(temporary.as_path())
                .unwrap()
                .is_symlink()
        );

        fs::remove_file(temporary.as_path()).unwrap();
        assert!(
            !super::super::apply::reconcile_candidate_file_operation(
                &request,
                &mut locked,
                &[],
                vec![],
                &mut None,
                None,
            )
            .unwrap()
        );
        let (_, fresh) =
            super::super::apply::plan_candidate_file_apply(&request, &locked, &[]).unwrap();
        assert!(
            fresh
                .claims
                .protected
                .iter()
                .any(|path| path.declared.ends_with("independent.yaml"))
        );
        assert!(
            !fresh
                .claims
                .files
                .iter()
                .any(|claim| claim.kind.temporary())
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "run in a private mount namespace with disposable mount capability"]
    fn native_directory_copy_proves_both_routes_from_the_common_anchor() {
        let fixture = Fixture::new();
        let mut claims = fixture.candidate(MAIN).claims;
        claims.protected.retain(|protected| protected.store);
        let home = fixture.0.join("home");
        let tree = fixture.claim("target", FileClaimKind::Tree);
        assert!(claims.verify_disjoint(&tree).is_ok());
        let status = std::process::Command::new("mount")
            .arg("--bind")
            .arg(fixture.0.join("store/source"))
            .arg(&home)
            .status()
            .unwrap();
        assert!(status.success());
        let result = claims.verify_disjoint(&tree);
        let status = std::process::Command::new("umount")
            .arg(&home)
            .status()
            .unwrap();
        assert!(status.success());
        assert_eq!(result.unwrap_err().kind, ClaimIssueKind::Unavailable);
    }

    #[test]
    fn directory_copy_lexical_overlap_checks_missing_claims_and_protected_areas() {
        use crate::domain::path_claims::ProtectedClaim;
        let fixture = Fixture::new();
        let claims = fixture.candidate(MAIN).claims;
        let verify = |relative, kind| {
            let mut claims = claims.clone();
            let mut other = fixture.claim(relative, kind);
            other.resource_id = FullyQualifiedResourceId::parse("base/other").unwrap();
            claims.add_file(other).unwrap();
            claims.lexical_issues()
        };
        assert!(!verify("target", FileClaimKind::Target).is_empty());
        assert!(!verify("target/child", FileClaimKind::Target).is_empty());
        assert!(verify("target-extra", FileClaimKind::Target).is_empty());
        for (relative, directory, overlaps) in [
            ("target/control.yaml", false, true),
            ("target/store", true, true),
            ("target-volume", true, false),
        ] {
            let mut claims = claims.clone();
            let path = fixture.claim(relative, FileClaimKind::Target).path;
            claims.protected.insert(ProtectedClaim {
                declared: path.as_path().to_owned(),
                lexical: Some(path),
                directory,
                store: false,
            });
            assert_eq!(!claims.lexical_issues().is_empty(), overlaps);
        }
    }

    #[cfg(windows)]
    #[test]
    fn directory_copy_ntfs_claims_reject_missing_case_and_short_name_aliases() {
        let fixture = Fixture::new();
        let candidate = fixture.candidate(MAIN);
        let tree = fixture.claim("target", FileClaimKind::Tree);
        let mut claims = candidate.claims.clone();
        let alias = fixture.claim("TARGET", FileClaimKind::Target);
        claims.add_file(alias).unwrap();
        assert_eq!(
            claims.verify_disjoint(&tree).unwrap_err().kind,
            ClaimIssueKind::Overlap
        );

        let mut claims = candidate.claims;
        let mut long = fixture.claim("abc def", FileClaimKind::Tree);
        let possible_alias = fixture.claim("ABCDEF~1", FileClaimKind::Target);
        long.resource_id = FullyQualifiedResourceId::parse("base/other").unwrap();
        claims.files.clear();
        claims.add_file(long.clone()).unwrap();
        claims.add_file(possible_alias).unwrap();
        assert_eq!(
            claims.verify_disjoint(&long).unwrap_err().kind,
            ClaimIssueKind::Unavailable
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn directory_copy_stale_uses_target_without_discovering_the_old_source() {
        let fixture = Fixture::new();
        let candidate = fixture.candidate(MAIN);
        let original = &candidate.directory_copies[0];
        let old = KnownDirectoryCopy {
            resource_id: original.resource_id.clone(),
            definition_hash: directory_copy_definition_hash(&original.definition).unwrap(),
            definition: original.definition.clone(),
            applied_tree: original.source_tree.clone(),
        };
        fs::rename(
            fixture.0.join("store/source"),
            fixture.0.join("home/target"),
        )
        .unwrap();
        fs::remove_dir(fixture.0.join("store")).unwrap();
        fixture.profile(false);
        let healthy = fixture.candidate(" {}\n");
        let known = std::slice::from_ref(&old);
        let withdrawal = plan(&healthy, known);
        assert!(
            withdrawal.plan.is_executable(),
            "{:?}",
            withdrawal.plan.diagnostics()
        );
        assert_eq!(
            withdrawal.plan.resource_actions()[0].kind(),
            ActionKind::RemoveDirectoryCopy
        );
        assert!(
            withdrawal
                .claims
                .files
                .contains(&fixture.claim("target", FileClaimKind::Tree))
        );

        let unavailable = fixture
            .candidate("\n  unrelated: { type: local, properties: { path: missing-store } }\n");
        assert!(matches!(plan(&unavailable, known).plan.diagnostics(),
            [Diagnostic::DirectoryCopyBlocked { reason: DirectoryCopyBlockReason::DisjointnessUnavailable(path), .. }]
                if path == &fixture.0.join("missing-store")));

        std::os::unix::fs::symlink(fixture.0.join("home/target"), fixture.0.join("store-alias"))
            .unwrap();
        let aliased = fixture
            .candidate("\n  unrelated: { type: local, properties: { path: store-alias } }\n");
        assert!(matches!(plan(&aliased, known).plan.diagnostics(),
            [Diagnostic::DirectoryCopyBlocked { reason: DirectoryCopyBlockReason::PathConflict(path), .. }]
                if path == &fixture.0.join("store-alias")));

        fs::remove_dir_all(fixture.0.join("home/target")).unwrap();
        let forgotten = plan(&healthy, known);
        assert!(forgotten.plan.is_executable());
        assert_eq!(
            forgotten.plan.resource_actions()[0].kind(),
            ActionKind::ForgetMissing
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn directory_copy_recovery_guard_uses_fixed_claims_only_for_present_cleanup() {
        use crate::domain::file_link::{LinkTarget, ResolvedFileLink};
        use crate::domain::known::KnownFileLink;
        use crate::domain::plan::PlannedAction;
        use crate::inspection::file_link::FileLinkInspector;
        let fixture = Fixture::new();
        let previous = ResolvedFileLink::new(
            FullyQualifiedResourceId::parse("base/link").unwrap(),
            ResolvedPath::new(fixture.0.join("store/source/old")).unwrap(),
            ResolvedPath::new(fixture.0.join("home/link")).unwrap(),
        )
        .unwrap();
        let desired = ResolvedFileLink::new(
            previous.resource_id().clone(),
            ResolvedPath::new(fixture.0.join("store/source/data")).unwrap(),
            previous.target_path().clone(),
        )
        .unwrap();
        let path = ResolvedPath::new(fixture.0.join("home/target")).unwrap();
        let action = RecordedAction::replace_link(
            &PlannedAction::replace_link(desired.clone(), KnownFileLink::from_resolved(&previous))
                .unwrap(),
            path.clone(),
        )
        .unwrap();
        let inspector = FileLinkInspector::new(&fixture.0.join("home")).unwrap();
        assert_eq!(
            RecoveryCleanup::Guarded(None).check(&action, &inspector),
            Ok(false)
        );
        std::os::unix::fs::symlink(
            LinkTarget::new(desired.source_path().clone())
                .as_path()
                .as_path(),
            path.as_path(),
        )
        .unwrap();
        assert_eq!(
            RecoveryCleanup::Guarded(None)
                .check(&action, &inspector)
                .unwrap_err()
                .kind,
            ClaimIssueKind::Unavailable
        );
        let candidate = fixture.candidate(MAIN);
        let context =
            recovery_claims(candidate.claims, &KnownState::empty(), &[], [&action], []).unwrap();
        assert_eq!(
            RecoveryCleanup::Guarded(Some(&context))
                .check(&action, &inspector)
                .unwrap_err()
                .kind,
            ClaimIssueKind::Overlap
        );
        assert!(fs::symlink_metadata(path.as_path()).unwrap().is_symlink());
    }
}
