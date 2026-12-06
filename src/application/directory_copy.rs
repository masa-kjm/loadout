//! Candidate apply preparation and planning shared by file-only and mixed-effect apply.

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

pub(super) struct CandidatePlan {
    pub(super) plan: Plan,
    pub(super) claims: ClaimContext,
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
                diagnostics.push(diagnostic(issue));
                continue;
            }
            let actual =
                match observe_target(&claims.declared_home, &claims.canonical_home, &tree.path) {
                    TreeObservation::Missing => DirectoryCopyTarget::Missing,
                    TreeObservation::NonDirectory => DirectoryCopyTarget::NonDirectory,
                    TreeObservation::Complete(complete) => {
                        DirectoryCopyTarget::Complete(complete.manifest.fingerprint().clone())
                    }
                    TreeObservation::Unsafe { .. } => DirectoryCopyTarget::Unsafe,
                    TreeObservation::Unavailable { .. } => DirectoryCopyTarget::Unavailable,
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
