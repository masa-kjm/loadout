//! Dispatches recorded Directory Copy actions and coordinates their durable evidence.

use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;

use sha2::{Digest, Sha256};

use crate::domain::directory_copy::{
    DirectoryCopyAction, DirectoryCopyTemporary, KnownDirectoryCopy,
};
use crate::domain::ids::FullyQualifiedResourceId;
use crate::domain::path_claims::{ClaimContext, FileClaim, FileClaimKind};
use crate::domain::paths::ResolvedPath;
use crate::domain::plan::{Plan, PlannedDirectoryCopyAction, PlannedResourceAction};
use crate::executor::directory_copy::{TreeCapability, TreeExecutionError, TreeExecutor};
use crate::inspection::directory_copy::{CompleteTree, TreeObservation};
use crate::inspection::source::PhysicalStoreRoot;
use crate::state::directory_copy::{
    DirectoryCopyTransition as Transition, RecordedDirectoryCopyAction, TemporaryCleanupGuard,
};
use crate::state::operation::ActionStatus;
use crate::state::task_document::{TaskDocumentError, TaskLockedDocument};

#[derive(Debug)]
pub(in crate::application) enum TreeActionError {
    State(TaskDocumentError),
    Filesystem(TreeExecutionError),
    Evidence(String),
}

impl fmt::Display for TreeActionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::State(error) => error.fmt(formatter),
            Self::Filesystem(error) => error.fmt(formatter),
            Self::Evidence(message) => message.fmt(formatter),
        }
    }
}

impl From<TaskDocumentError> for TreeActionError {
    fn from(error: TaskDocumentError) -> Self {
        Self::State(error)
    }
}

impl From<TreeExecutionError> for TreeActionError {
    fn from(error: TreeExecutionError) -> Self {
        Self::Filesystem(error)
    }
}

struct ActionPaths<'a> {
    claims: &'a ClaimContext,
    target: FileClaim,
    temporary: Option<FileClaim>,
}

impl<'a> ActionPaths<'a> {
    fn new(
        claims: &'a ClaimContext,
        effect: &KnownDirectoryCopy,
        temporary: Option<&DirectoryCopyTemporary>,
    ) -> Self {
        Self {
            claims,
            target: claim(effect, &effect.definition.target_path, FileClaimKind::Tree),
            temporary: temporary
                .map(|temporary| claim(effect, &temporary.path, FileClaimKind::TreeTemporary)),
        }
    }

    fn verify(&self) -> Result<(), TreeExecutionError> {
        self.claims
            .verify_disjoint(&self.target)
            .map_err(TreeExecutionError::Claim)?;
        if let Some(temporary) = &self.temporary {
            self.claims
                .verify_disjoint(temporary)
                .map_err(TreeExecutionError::Claim)?;
        }
        Ok(())
    }
}

fn claim(effect: &KnownDirectoryCopy, path: &ResolvedPath, kind: FileClaimKind) -> FileClaim {
    FileClaim {
        resource_id: effect.resource_id.clone(),
        path: path.clone(),
        kind,
    }
}

fn effect(action: &DirectoryCopyAction) -> &KnownDirectoryCopy {
    match action {
        DirectoryCopyAction::Create { final_effect, .. }
        | DirectoryCopyAction::Replace { final_effect, .. } => final_effect,
        DirectoryCopyAction::Remove(old) | DirectoryCopyAction::ForgetMissing(old) => old,
    }
}

fn check_target(
    executor: &TreeExecutor<'_>,
    action: &DirectoryCopyAction,
) -> Result<Option<CompleteTree>, TreeExecutionError> {
    match action {
        DirectoryCopyAction::Create { final_effect, .. }
        | DirectoryCopyAction::ForgetMissing(final_effect) => {
            executor.require_missing(&final_effect.definition.target_path)?;
            Ok(None)
        }
        DirectoryCopyAction::Replace { old, .. } | DirectoryCopyAction::Remove(old) => executor
            .require_tree(&old.definition.target_path, old.applied_tree.fingerprint())
            .map(Some),
    }
}

fn source_store<'a>(
    source: Option<&'a PhysicalStoreRoot>,
    id: &FullyQualifiedResourceId,
) -> Result<&'a PhysicalStoreRoot, TreeActionError> {
    source.ok_or_else(|| {
        TreeActionError::Evidence(format!(
            "Directory Copy {id} lacks its verified Source store"
        ))
    })
}

pub(in crate::application) fn preflight_tree(
    claims: &ClaimContext,
    action: &PlannedDirectoryCopyAction,
    source: Option<&PhysicalStoreRoot>,
) -> Result<(), TreeActionError> {
    let executor = TreeExecutor::new(&claims.declared_home, &claims.canonical_home);
    let effect = match action {
        PlannedDirectoryCopyAction::Mutation(action) => effect(action),
        PlannedDirectoryCopyAction::Noop(known) => known,
    };
    let target = &effect.definition.target_path;
    let check = || -> Result<(), TreeActionError> {
        ActionPaths::new(claims, effect, None).verify()?;
        let PlannedDirectoryCopyAction::Mutation(action) = action else {
            let store = source_store(source, &effect.resource_id)?;
            let fingerprint = effect.applied_tree.fingerprint();
            executor.require_source(store, &effect.definition.source_path, fingerprint)?;
            executor.require_tree(target, fingerprint)?;
            return Ok(());
        };
        let removal = check_target(&executor, action)?;
        match action {
            DirectoryCopyAction::Create { .. } | DirectoryCopyAction::Replace { .. } => {
                let store = source_store(source, &effect.resource_id)?;
                executor.require_source(
                    store,
                    &effect.definition.source_path,
                    effect.applied_tree.fingerprint(),
                )?;
                executor.require_capabilities(target, TreeCapability::StageAndPublish)?;
            }
            DirectoryCopyAction::Remove(_) => {}
            DirectoryCopyAction::ForgetMissing(_) => {
                executor.require_capabilities(target, TreeCapability::Forget)?
            }
        }
        if let Some(removal) = removal {
            executor.require_capabilities(target, TreeCapability::Remove)?;
            executor.require_removal_inventory(target, &removal)?;
        }
        Ok(())
    };
    check().map_err(|error| {
        TreeActionError::Evidence(format!(
            "Directory Copy {} preflight at {}: {error}",
            effect.resource_id,
            target.as_path().display()
        ))
    })
}

pub(in crate::application) fn reserve_tree_temporaries(
    plan: &Plan,
) -> Result<BTreeMap<String, DirectoryCopyTemporary>, TreeActionError> {
    let graph = plan.graph().ok_or_else(|| {
        TreeActionError::Evidence("Directory Copy plan has no action graph".into())
    })?;
    let mut temporaries = BTreeMap::new();
    for planned in plan.resource_actions() {
        let PlannedResourceAction::DirectoryCopy(tree) = planned else {
            continue;
        };
        let PlannedDirectoryCopyAction::Mutation(
            DirectoryCopyAction::Create { final_effect, .. }
            | DirectoryCopyAction::Replace { final_effect, .. },
        ) = tree.as_ref()
        else {
            continue;
        };
        let node = graph
            .actions
            .iter()
            .find(|node| node.resource_id == final_effect.resource_id)
            .ok_or_else(|| {
                TreeActionError::Evidence("Directory Copy action is absent from the graph".into())
            })?;
        let target = &final_effect.definition.target_path;
        let parent = target.as_path().parent().ok_or_else(|| {
            TreeActionError::Evidence("Directory Copy Target has no parent".into())
        })?;
        let nonce = crate::state::repository::new_operation_id();
        let name = if crate::inspection::path_claims::use_short_temporary_name(target) {
            let hash = Sha256::digest(nonce.as_str().as_bytes());
            let number = u32::from_be_bytes([hash[0], hash[1], hash[2], hash[3]]);
            format!("L{:07X}", number & 0x0fff_ffff)
        } else {
            format!(".loadout-tree-{}", nonce.as_str())
        };
        let path = ResolvedPath::new(parent.join(name))
            .map_err(|error| TreeActionError::Evidence(error.to_string()))?;
        temporaries.insert(
            node.id.clone(),
            DirectoryCopyTemporary {
                path,
                fingerprint: final_effect.applied_tree.fingerprint().clone(),
            },
        );
    }
    Ok(temporaries)
}

fn recorded(
    locked: &TaskLockedDocument,
    action_id: &str,
) -> Result<RecordedDirectoryCopyAction, TreeActionError> {
    locked
        .document()
        .operation()
        .ok_or(TaskDocumentError::Invalid(
            "no active Directory Copy operation",
        ))?
        .directory_copy_action(action_id)?
        .ok_or(TaskDocumentError::Invalid("Directory Copy action is absent").into())
}

pub(in crate::application) fn execute_tree(
    locked: &mut TaskLockedDocument,
    action_id: &str,
    claims: &ClaimContext,
    source: Option<&PhysicalStoreRoot>,
) -> Result<(), TreeActionError> {
    let action = recorded(locked, action_id)?;
    let effect = effect(action.action());
    let executor = TreeExecutor::new(&claims.declared_home, &claims.canonical_home);
    let paths = ActionPaths::new(claims, effect, action.temporary());
    locked.record_directory_copy_progress(action_id, Transition::Running)?;
    let mut staged = None;
    let outcome = run_tree(
        &executor,
        &paths,
        &action,
        source,
        &mut staged,
        &mut |transition| locked.record_directory_copy_progress(action_id, transition),
    );
    if let Err(error) = outcome {
        if matches!(error, TreeActionError::State(_)) {
            return Err(error);
        }
        let active = recorded(locked, action_id)?;
        let progress = active.progress();
        let mut proof = error.to_string();
        if matches!(
            error,
            TreeActionError::Filesystem(TreeExecutionError::StagedSubstituted { .. })
        ) && progress.temporary_cleanup_guard == Some(TemporaryCleanupGuard::Checking)
        {
            locked.record_directory_copy_progress(action_id, Transition::BlockGuard)?;
        } else if matches!(
            error,
            TreeActionError::Filesystem(TreeExecutionError::Durability { .. })
        ) || progress.temporary_cleanup_guard == Some(TemporaryCleanupGuard::Checking)
        {
            locked.record_directory_copy_progress(action_id, Transition::Uncertain)?;
        } else {
            let decision = classify_tree(
                &executor,
                &active,
                Some(claims),
                staged,
                &mut |transition| locked.record_directory_copy_progress(action_id, transition),
            )?;
            if let Some(issue) = decision.issue {
                proof = format!("{proof}. {issue}");
            }
            if recorded(locked, action_id)?.status() == ActionStatus::Running {
                if decision.status == ActionStatus::Succeeded && paths.verify().is_ok() {
                    locked.record_directory_copy_progress(action_id, Transition::Succeeded)?;
                    return Ok(());
                }
                locked.record_directory_copy_progress(
                    action_id,
                    match decision.status {
                        ActionStatus::Failed => Transition::Failed,
                        _ => Transition::Uncertain,
                    },
                )?;
            }
        }
        let active = recorded(locked, action_id)?;
        return Err(TreeActionError::Evidence(describe(&active, &proof)));
    }
    locked.record_directory_copy_progress(action_id, Transition::Succeeded)?;
    Ok(())
}

fn run_tree(
    executor: &TreeExecutor<'_>,
    paths: &ActionPaths<'_>,
    action: &RecordedDirectoryCopyAction,
    source: Option<&PhysicalStoreRoot>,
    staged: &mut Option<CompleteTree>,
    record: &mut dyn FnMut(Transition) -> Result<(), TaskDocumentError>,
) -> Result<(), TreeActionError> {
    let target = action.target_path();
    paths.verify()?;
    let old_tree = check_target(executor, action.action())?;
    if let Some(temporary) = action.temporary() {
        drop(old_tree);
        let final_effect = effect(action.action());
        let source_path = &final_effect.definition.source_path;
        let store = source_store(source, action.resource_id())?;
        let mut first = true;
        *staged = Some(executor.stage(
            store,
            source_path,
            &temporary.path,
            &temporary.fingerprint,
            || {
                if first {
                    first = false;
                    check_target(executor, action.action())?;
                }
                paths.verify()
            },
        )?);
        record(Transition::Staged)?;
        let staged = staged.as_ref().expect("stage completed");
        if matches!(action.action(), DirectoryCopyAction::Replace { .. }) {
            let old = action.old().expect("replacement has recorded Known");
            let old_tree = executor.require_tree(target, old.applied_tree.fingerprint())?;
            record(Transition::RemovalStarted)?;
            record(Transition::ArmGuard)?;
            let mut verify_staged_tree = true;
            let result = executor.remove(target, old_tree, false, |first| {
                if first {
                    #[cfg(test)]
                    crate::test_support::execution_boundary(
                        crate::test_support::ExecutionBoundary::BeforeDirectoryRemoval,
                    )
                    .map_err(|source| TreeExecutionError::Filesystem {
                        path: target.as_path().to_owned(),
                        source,
                    })?;
                    executor.require_source(store, source_path, &temporary.fingerprint)?;
                } else {
                    let disjoint = paths.verify();
                    #[cfg(test)]
                    crate::test_support::execution_boundary(
                        crate::test_support::ExecutionBoundary::AfterRemovalDisjointnessCheck,
                    )
                    .map_err(|source| TreeExecutionError::Filesystem {
                        path: target.as_path().to_owned(),
                        source,
                    })?;
                    if disjoint.is_ok() && std::mem::take(&mut verify_staged_tree) {
                        executor.verify_staged(&temporary.path, &temporary.fingerprint, staged)?;
                    } else {
                        executor.check_staged_association(&temporary.path, staged)?;
                    }
                    disjoint?;
                }
                Ok(())
            });
            settle_guard(executor, temporary, staged, &result, record)?;
            result?;
        }
        record(Transition::PublicationAttempted)?;
        record(Transition::ArmGuard)?;
        let result = executor.publish(
            &temporary.path,
            target,
            &temporary.fingerprint,
            staged,
            |validate_source| {
                if validate_source {
                    executor.require_source(store, source_path, &temporary.fingerprint)?;
                } else {
                    paths.verify()?;
                }
                Ok(())
            },
        );
        if result.is_ok() {
            record(Transition::PublicationVerified)?;
            record(Transition::ClearGuard)?;
        } else {
            settle_guard(executor, temporary, staged, &result, record)?;
        }
        result?;
    } else if let Some(old_tree) = old_tree {
        record(Transition::RemovalStarted)?;
        executor.remove(target, old_tree, false, |_| paths.verify())?;
    }
    Ok(())
}

fn settle_guard(
    executor: &TreeExecutor<'_>,
    temporary: &DirectoryCopyTemporary,
    staged: &CompleteTree,
    result: &Result<(), TreeExecutionError>,
    record: &mut dyn FnMut(Transition) -> Result<(), TaskDocumentError>,
) -> Result<(), TreeActionError> {
    if matches!(
        result,
        Err(TreeExecutionError::StagedAssociation { .. }
            | TreeExecutionError::StagedSubstituted { .. }
            | TreeExecutionError::Durability { .. }
            | TreeExecutionError::PublicationUnverified { .. })
    ) {
        return Ok(());
    }
    // A failed operation may have lost the original root even when its primitive did not report that fact.
    executor.check_staged_association(&temporary.path, staged)?;
    record(Transition::ClearGuard)?;
    Ok(())
}

pub(in crate::application) struct TreeRecovery {
    pub(in crate::application) status: ActionStatus,
    pub(in crate::application) temporary_cleaned: bool,
    pub(in crate::application) issue: Option<String>,
}

pub(in crate::application) fn recover_tree(
    locked: &mut TaskLockedDocument,
    action_id: &str,
    home: &Path,
    claims: Option<&ClaimContext>,
    report_temporary_cleanup: impl FnOnce(),
) -> Result<TreeRecovery, TreeActionError> {
    let action = recorded(locked, action_id)?;
    let canonical = std::fs::canonicalize(home)
        .ok()
        .and_then(|path| ResolvedPath::from_platform_canonicalized(path).ok());
    let declared = ResolvedPath::new(home.to_path_buf()).ok();
    let mut decision = match (declared, canonical) {
        (Some(declared), Some(canonical)) => {
            let executor = TreeExecutor::new(&declared, &canonical);
            classify_tree(&executor, &action, claims, None, &mut |_| {
                Err(TaskDocumentError::Invalid(
                    "recovery cannot arm an execution guard",
                ))
            })?
        }
        _ => uncertain(
            false,
            "unable to establish the declared home's physical association",
        ),
    };
    if decision.temporary_cleaned {
        report_temporary_cleanup();
    }
    locked.record_directory_copy_progress(
        action_id,
        match decision.status {
            ActionStatus::Succeeded => Transition::RecoveredSucceeded,
            ActionStatus::Failed => Transition::RecoveredFailed,
            _ => Transition::Uncertain,
        },
    )?;
    if let Some(issue) = decision.issue.take() {
        decision.issue = Some(describe(&recorded(locked, action_id)?, &issue));
    }
    Ok(decision)
}

fn decision(status: ActionStatus) -> TreeRecovery {
    TreeRecovery {
        status,
        temporary_cleaned: false,
        issue: None,
    }
}

fn uncertain(temporary_cleaned: bool, proof: impl Into<String>) -> TreeRecovery {
    TreeRecovery {
        status: ActionStatus::Uncertain,
        temporary_cleaned,
        issue: Some(proof.into()),
    }
}

fn describe(action: &RecordedDirectoryCopyAction, proof: &str) -> String {
    let temporary = action
        .temporary()
        .map(|temporary| format!(", temporary {}", temporary.path.as_path().display()))
        .unwrap_or_default();
    let status = action.status();
    let guidance = if status == ActionStatus::Uncertain || status == ActionStatus::Running {
        " Preserve unproven entries before moving them out of the recorded paths or restoring a recorded tree, then retry apply."
    } else {
        ""
    };
    format!(
        "Directory Copy {} ({status:?}), Target {}{temporary}, progress {:?}: {proof}.{guidance}",
        action.resource_id(),
        action.target_path().as_path().display(),
        action.progress()
    )
}

fn matches_tree(observation: &TreeObservation, effect: &KnownDirectoryCopy) -> bool {
    matches!(observation, TreeObservation::Complete(tree)
        if tree.manifest.fingerprint() == effect.applied_tree.fingerprint())
}

fn publishing_failure_eligible(
    action: &RecordedDirectoryCopyAction,
    observation: &TreeObservation,
) -> bool {
    let progress = action.progress();
    if progress.publication_verified {
        return false;
    }
    match action.action() {
        DirectoryCopyAction::Create { .. } => matches!(observation, TreeObservation::Missing),
        DirectoryCopyAction::Replace { old, final_effect } => {
            (matches_tree(observation, old)
                && (!progress.publication_attempted
                    || old.applied_tree.fingerprint() != final_effect.applied_tree.fingerprint()))
                || (progress.removal_started && matches!(observation, TreeObservation::Missing))
        }
        _ => false,
    }
}

fn classify_tree(
    executor: &TreeExecutor<'_>,
    action: &RecordedDirectoryCopyAction,
    claims: Option<&ClaimContext>,
    staged: Option<CompleteTree>,
    record: &mut dyn FnMut(Transition) -> Result<(), TaskDocumentError>,
) -> Result<TreeRecovery, TreeActionError> {
    let target = action.target_path();
    let progress = action.progress();
    match action.action() {
        DirectoryCopyAction::ForgetMissing(_) => Ok(match executor.require_missing(target) {
            Ok(()) => decision(ActionStatus::Succeeded),
            Err(_) if executor.require_present(target).is_ok() => decision(ActionStatus::Failed),
            Err(error) => uncertain(
                false,
                format!("safe Target presence or absence is unproved: {error}"),
            ),
        }),
        DirectoryCopyAction::Remove(old) => {
            let observed = executor.observe(target);
            Ok(match observed {
                TreeObservation::Missing if progress.removal_started => {
                    match executor.sync_missing(target) {
                        Ok(()) => decision(ActionStatus::Succeeded),
                        Err(error) => uncertain(false, error.to_string()),
                    }
                }
                _ if matches_tree(&observed, old) => decision(ActionStatus::Failed),
                _ => uncertain(
                    false,
                    format!(
                        "withdrawal requires the recorded old tree or durable removal followed by safe absence: {observed}"
                    ),
                ),
            })
        }
        DirectoryCopyAction::Create { final_effect, .. }
        | DirectoryCopyAction::Replace { final_effect, .. } => {
            let observed = executor.observe(target);
            let temporary = action
                .temporary()
                .expect("publishing action has a temporary");
            if progress.publication_verified {
                if !matches_tree(&observed, final_effect) {
                    return Ok(uncertain(
                        false,
                        format!(
                            "verified publication requires the complete recorded final tree: {observed}"
                        ),
                    ));
                }
                return Ok(match executor.require_missing(&temporary.path) {
                    Ok(()) => decision(ActionStatus::Succeeded),
                    Err(error) => uncertain(
                        false,
                        format!("verified publication requires safe temporary absence: {error}"),
                    ),
                });
            }
            if !publishing_failure_eligible(action, &observed) {
                return Ok(uncertain(
                    false,
                    format!(
                        "the Target does not prove an eligible failure and lacks verified publication: {observed}"
                    ),
                ));
            }
            drop(observed);
            let cleaned =
                match resolve_temporary(executor, action, temporary, claims, staged, record)? {
                    Ok(cleaned) => cleaned,
                    Err(issue) => return Ok(issue),
                };
            let fresh = executor.observe(target);
            Ok(if publishing_failure_eligible(action, &fresh) {
                TreeRecovery {
                    temporary_cleaned: cleaned,
                    ..decision(ActionStatus::Failed)
                }
            } else {
                uncertain(
                    cleaned,
                    format!("the Target no longer proves an eligible failure: {fresh}"),
                )
            })
        }
    }
}

fn resolve_temporary(
    executor: &TreeExecutor<'_>,
    action: &RecordedDirectoryCopyAction,
    temporary: &DirectoryCopyTemporary,
    claims: Option<&ClaimContext>,
    staged: Option<CompleteTree>,
    record: &mut dyn FnMut(Transition) -> Result<(), TaskDocumentError>,
) -> Result<Result<bool, TreeRecovery>, TreeActionError> {
    let progress = action.progress();
    let mut cleaned = false;
    if executor.require_missing(&temporary.path).is_err() {
        if !progress.temporary_staged
            || progress.temporary_cleanup_guard != Some(TemporaryCleanupGuard::Clear)
        {
            return Ok(Err(uncertain(
                false,
                "temporary absence is unproved and cleanup requires durable staging and a clear cleanup guard",
            )));
        }
        let Some(claims) = claims else {
            return Ok(Err(uncertain(
                false,
                "physical disjointness of the present temporary is unproved because cleanup claims are unavailable",
            )));
        };
        let paths = ActionPaths::new(claims, effect(action.action()), Some(temporary));
        let executing = staged.is_some();
        let inventory = if let Some(staged) = staged {
            record(Transition::ArmGuard)?;
            match executor.verify_staged(&temporary.path, &temporary.fingerprint, &staged) {
                Ok(tree) => tree,
                Err(error) => {
                    if matches!(error, TreeExecutionError::StagedSubstituted { .. }) {
                        record(Transition::BlockGuard)?;
                    }
                    return Ok(Err(uncertain(false, error.to_string())));
                }
            }
        } else {
            match executor.observe(&temporary.path) {
                TreeObservation::Complete(tree)
                    if tree.manifest.fingerprint() == &temporary.fingerprint =>
                {
                    tree
                }
                observed => {
                    return Ok(Err(uncertain(
                        false,
                        format!("temporary does not prove the recorded staged tree: {observed}"),
                    )));
                }
            }
        };
        if let Err(error) = executor.remove(&temporary.path, inventory, executing, |first| {
            if first && !publishing_failure_eligible(action, &executor.observe(action.target_path())) {
                return Err(TreeExecutionError::Proof {
                    path: action.target_path().as_path().to_owned(),
                    requirement: "Target no longer proves an eligible failure before temporary cleanup",
                });
            }
            paths.verify()
        }) {
            if executing && matches!(error, TreeExecutionError::StagedSubstituted { .. }) {
                record(Transition::BlockGuard)?;
            }
            return Ok(Err(uncertain(false, error.to_string())));
        }
        if executing {
            record(Transition::ClearGuard)?;
        }
        cleaned = true;
    }
    if progress.temporary_staged
        && !cleaned
        && let Err(error) = executor.sync_missing(&temporary.path)
    {
        return Ok(Err(uncertain(false, error.to_string())));
    }
    Ok(Ok(cleaned))
}
