use super::super::*;
use super::fixtures::TestWorkspace;
use crate::domain::desired::{ResolvedDesired, ResolvedResource};
use crate::domain::file_copy::{ContentFingerprint, ResolvedFileCopy};
use crate::domain::file_link::ResolvedFileLink;
#[cfg(unix)]
use crate::domain::hashes::DesiredHash;
use crate::domain::ids::ProfileId;
#[cfg(unix)]
use crate::domain::known::{KnownDirectoryLink, KnownState};
use crate::domain::known::{KnownFileCopy, KnownResource};
use crate::domain::paths::SourceRelativePath;
use crate::domain::plan::{PlannedEffectHandoff, PlannedFileCopyAction};
use crate::inspection::source::{resolve_store_root, verify_regular_source};
#[cfg(unix)]
use crate::state::operation::{OperationId, OperationRecord};
use crate::state::repository::{CommitError, CommitStage};
use sha2::{Digest, Sha256};
use std::fs;

#[cfg(unix)]
#[test]
fn directory_relocation_with_both_old_and_new_entries_is_uncertain() {
    use std::os::unix::fs::symlink;
    let workspace = TestWorkspace::new();
    fs::create_dir_all(workspace.path("store/old")).unwrap();
    fs::create_dir_all(workspace.path("store/new")).unwrap();
    let old = KnownDirectoryLink::new(
        FullyQualifiedResourceId::parse("base/nvim").unwrap(),
        ResolvedPath::new(workspace.path("store/old")).unwrap(),
        ResolvedPath::new(workspace.path("home/old")).unwrap(),
        LinkTarget::new(ResolvedPath::new(workspace.path("store/old")).unwrap()),
    )
    .unwrap();
    let new = KnownDirectoryLink::new(
        old.resource_id().clone(),
        ResolvedPath::new(workspace.path("store/new")).unwrap(),
        ResolvedPath::new(workspace.path("home/new")).unwrap(),
        LinkTarget::new(ResolvedPath::new(workspace.path("store/new")).unwrap()),
    )
    .unwrap();
    symlink(old.link_target().as_path(), old.target_path().as_ref()).unwrap();
    symlink(new.link_target().as_path(), new.target_path().as_ref()).unwrap();
    let action = RecordedAction::from_persisted_directory_link(
        ActionKind::RelocateDirectoryLink,
        old.resource_id().clone(),
        Some(old.clone()),
        Some(new),
        None,
        None,
        TargetCondition::ExpectedDirectoryLink {
            target_path: old.target_path().clone(),
            link_target: old.link_target().clone(),
        },
        TargetCondition::ExpectedDirectoryLink {
            target_path: ResolvedPath::new(workspace.path("home/new")).unwrap(),
            link_target: LinkTarget::new(ResolvedPath::new(workspace.path("store/new")).unwrap()),
        },
        ActionStatus::Running,
    )
    .unwrap();
    let inspector = FileLinkInspector::new(workspace.path("home").as_path()).unwrap();
    assert_eq!(
        recovery_decision(&inspector, &action).unwrap(),
        RecoveryDecision::Uncertain
    );
}

#[cfg(unix)]
#[test]
fn directory_ownership_handoff_recovery_succeeds_for_same_and_changed_sources() {
    use std::os::unix::fs::symlink;
    for (name, old_source, final_source, temporary) in [
        ("same", "store/nvim", "store/nvim", None),
        (
            "changed",
            "store/nvim-old",
            "store/nvim-new",
            Some("home/.config/.nvim.loadout-tmp"),
        ),
    ] {
        let workspace = TestWorkspace::new();
        fs::create_dir_all(workspace.path(old_source)).unwrap();
        fs::create_dir_all(workspace.path(final_source)).unwrap();
        fs::create_dir_all(workspace.path("home/.config")).unwrap();
        let target = ResolvedPath::new(workspace.path("home/.config/nvim")).unwrap();
        let old = KnownDirectoryLink::new(
            FullyQualifiedResourceId::parse("base/nvim-old").unwrap(),
            ResolvedPath::new(workspace.path(old_source)).unwrap(),
            target.clone(),
            LinkTarget::new(ResolvedPath::new(workspace.path(old_source)).unwrap()),
        )
        .unwrap();
        let final_effect = KnownDirectoryLink::new(
            FullyQualifiedResourceId::parse("base/nvim-new").unwrap(),
            ResolvedPath::new(workspace.path(final_source)).unwrap(),
            target.clone(),
            LinkTarget::new(ResolvedPath::new(workspace.path(final_source)).unwrap()),
        )
        .unwrap();
        symlink(final_effect.link_target().as_path(), target.as_ref()).unwrap();
        let action = RecordedAction::from_persisted_directory_link(
            ActionKind::ReplaceOwnership,
            final_effect.resource_id().clone(),
            Some(old.clone()),
            Some(final_effect.clone()),
            Some(old.resource_id().clone()),
            temporary.map(|path| ResolvedPath::new(workspace.path(path)).unwrap()),
            TargetCondition::ExpectedDirectoryLink {
                target_path: old.target_path().clone(),
                link_target: old.link_target().clone(),
            },
            TargetCondition::ExpectedDirectoryLink {
                target_path: final_effect.target_path().clone(),
                link_target: final_effect.link_target().clone(),
            },
            ActionStatus::Running,
        )
        .unwrap();
        let inspector = FileLinkInspector::new(workspace.path("home").as_path()).unwrap();
        assert_eq!(
            recovery_decision(&inspector, &action).unwrap(),
            RecoveryDecision::Succeeded,
            "{name}"
        );
    }
}

#[cfg(unix)]
#[test]
fn directory_replacement_temporary_interruption_recovers_old_known_state() {
    use std::os::unix::fs::symlink;

    let workspace = TestWorkspace::new();
    fs::create_dir_all(workspace.path("store/old")).unwrap();
    fs::create_dir_all(workspace.path("store/new")).unwrap();
    fs::create_dir_all(workspace.path("home/.config")).unwrap();
    let target = ResolvedPath::new(workspace.path("home/.config/nvim")).unwrap();
    let temporary = ResolvedPath::new(workspace.path("home/.config/.nvim.loadout-tmp")).unwrap();
    let old = KnownDirectoryLink::new(
        FullyQualifiedResourceId::parse("base/nvim").unwrap(),
        ResolvedPath::new(workspace.path("store/old")).unwrap(),
        target.clone(),
        LinkTarget::new(ResolvedPath::new(workspace.path("store/old")).unwrap()),
    )
    .unwrap();
    let final_effect = KnownDirectoryLink::new(
        old.resource_id().clone(),
        ResolvedPath::new(workspace.path("store/new")).unwrap(),
        target.clone(),
        LinkTarget::new(ResolvedPath::new(workspace.path("store/new")).unwrap()),
    )
    .unwrap();
    symlink(old.link_target().as_path(), target.as_ref()).unwrap();
    symlink(final_effect.link_target().as_path(), temporary.as_ref()).unwrap();
    let action = RecordedAction::from_persisted_directory_link(
        ActionKind::ReplaceDirectoryLink,
        old.resource_id().clone(),
        Some(old.clone()),
        Some(final_effect),
        None,
        Some(temporary.clone()),
        TargetCondition::ExpectedDirectoryLink {
            target_path: old.target_path().clone(),
            link_target: old.link_target().clone(),
        },
        TargetCondition::ExpectedDirectoryLink {
            target_path: target,
            link_target: LinkTarget::new(ResolvedPath::new(workspace.path("store/new")).unwrap()),
        },
        ActionStatus::Running,
    )
    .unwrap();
    let operation = OperationRecord::from_actions(
        OperationId::parse("directory-temporary-interruption").unwrap(),
        DesiredHash::parse(format!("sha256:{}", "a".repeat(64))).unwrap(),
        [(ActionId::parse("a1").unwrap(), action)],
    )
    .unwrap();
    let repository = StateRepository::new(ResolvedPath::new(workspace.path("state")).unwrap());
    let mut locked = repository.acquire_exclusive().unwrap();
    locked
        .install_state_for_test(KnownState::new([old.clone()]).unwrap(), operation)
        .unwrap();

    assert!(
        !reconcile_active_operation_with_retained_token_capability_for_test(
            &mut locked,
            workspace.path("home").as_path(),
        )
        .unwrap()
    );
    assert!(fs::symlink_metadata(temporary.as_ref()).is_err());
    assert_eq!(
        fs::read_link(old.target_path().as_ref()).unwrap(),
        old.link_target().as_path().as_ref()
    );
    assert!(locked.state().active_operation().is_none());
    assert_eq!(
        locked.state().known().get_variant(old.resource_id()),
        Some(&KnownResource::DirectoryLink(old))
    );
}

#[cfg(unix)]
#[test]
fn directory_replacement_cleanup_failure_aftermaths_retain_the_record_and_old_known() {
    use std::os::unix::fs::symlink;
    for aftermath in ["unexpected", "unsafe", "unremovable", "unavailable"] {
        let workspace = TestWorkspace::new();
        fs::create_dir_all(workspace.path("store/old")).unwrap();
        fs::create_dir_all(workspace.path("store/new")).unwrap();
        fs::create_dir_all(workspace.path("store/other")).unwrap();
        fs::create_dir_all(workspace.path("home/.config")).unwrap();
        let target = ResolvedPath::new(workspace.path("home/.config/nvim")).unwrap();
        let temporary =
            ResolvedPath::new(workspace.path("home/.config/.nvim.loadout-tmp")).unwrap();
        let old = KnownDirectoryLink::new(
            FullyQualifiedResourceId::parse("base/nvim").unwrap(),
            ResolvedPath::new(workspace.path("store/old")).unwrap(),
            target.clone(),
            LinkTarget::new(ResolvedPath::new(workspace.path("store/old")).unwrap()),
        )
        .unwrap();
        let final_effect = KnownDirectoryLink::new(
            old.resource_id().clone(),
            ResolvedPath::new(workspace.path("store/new")).unwrap(),
            target.clone(),
            LinkTarget::new(ResolvedPath::new(workspace.path("store/new")).unwrap()),
        )
        .unwrap();
        symlink(old.link_target().as_path(), target.as_ref()).unwrap();
        match aftermath {
            "unexpected" => symlink(workspace.path("store/other"), temporary.as_ref()).unwrap(),
            "unremovable" => symlink(workspace.path("store/new"), temporary.as_ref()).unwrap(),
            "unsafe" => {
                fs::remove_file(target.as_ref()).unwrap();
                fs::remove_dir(workspace.path("home/.config")).unwrap();
                symlink(
                    workspace.path("store/other"),
                    workspace.path("home/.config"),
                )
                .unwrap();
            }
            "unavailable" => fs::remove_dir_all(workspace.path("home")).unwrap(),
            _ => unreachable!(),
        }
        let action = RecordedAction::from_persisted_directory_link(
            ActionKind::ReplaceDirectoryLink,
            old.resource_id().clone(),
            Some(old.clone()),
            Some(final_effect),
            None,
            Some(temporary.clone()),
            TargetCondition::ExpectedDirectoryLink {
                target_path: old.target_path().clone(),
                link_target: old.link_target().clone(),
            },
            TargetCondition::ExpectedDirectoryLink {
                target_path: target.clone(),
                link_target: LinkTarget::new(
                    ResolvedPath::new(workspace.path("store/new")).unwrap(),
                ),
            },
            ActionStatus::Running,
        )
        .unwrap();
        let action_id = ActionId::parse("a1").unwrap();
        let operation = OperationRecord::from_actions(
            OperationId::parse(format!("directory-cleanup-{aftermath}")).unwrap(),
            DesiredHash::parse(format!("sha256:{}", "a".repeat(64))).unwrap(),
            [(action_id.clone(), action)],
        )
        .unwrap();
        let repository = StateRepository::new(ResolvedPath::new(workspace.path("state")).unwrap());
        let mut locked = repository.acquire_exclusive().unwrap();
        locked
            .install_state_for_test(KnownState::new([old.clone()]).unwrap(), operation)
            .unwrap();
        let retained = if aftermath == "unremovable" {
            reconcile_active_operation_with_action_and_cleanup(
                &mut locked,
                workspace.path("home").as_path(),
                &mut None,
                None,
                crate::application::directory_copy::RecoveryCleanup::Legacy,
                || {
                    FileLinkExecutor::new(workspace.path("home").as_path())
                        .ok()
                        .map(FileLinkExecutor::with_forced_capability_success_for_test)
                        .map(FileLinkExecutor::with_forced_directory_temporary_cleanup_failure_for_test)
                },
            )
        } else {
            reconcile_active_operation_with_retained_token_capability_for_test(
                &mut locked,
                workspace.path("home").as_path(),
            )
        };
        assert!(retained.unwrap(), "{aftermath}");
        let recorded = locked
            .state()
            .active_operation()
            .unwrap()
            .action(&action_id)
            .unwrap();
        assert_eq!(recorded.status(), ActionStatus::Uncertain, "{aftermath}");
        assert_eq!(recorded.temporary_path(), Some(&temporary), "{aftermath}");
        if aftermath == "unremovable" {
            assert!(
                fs::symlink_metadata(temporary.as_ref())
                    .unwrap()
                    .is_symlink()
            );
            assert_eq!(
                fs::read_link(temporary.as_ref()).unwrap(),
                workspace.path("store/new")
            );
        }
        assert_eq!(
            locked.state().known().get_variant(old.resource_id()),
            Some(&KnownResource::DirectoryLink(old)),
            "{aftermath}"
        );
    }
}

fn copy_fingerprint(contents: &[u8]) -> ContentFingerprint {
    let mut hasher = Sha256::new();
    hasher.update(contents);
    ContentFingerprint::parse(format!("sha256:{:x}", hasher.finalize())).unwrap()
}

fn copy_desired(
    workspace: &TestWorkspace,
    resource_id: FullyQualifiedResourceId,
    source_relative: &str,
    target: ResolvedPath,
    contents: &[u8],
) -> ResolvedFileCopy {
    workspace.write(source_relative, std::str::from_utf8(contents).unwrap());
    let store = resolve_store_root(&workspace.path("store")).unwrap();
    let source = verify_regular_source(
        &store,
        &SourceRelativePath::parse(source_relative.strip_prefix("store/").unwrap()).unwrap(),
    )
    .unwrap();
    ResolvedFileCopy::new(
        resource_id,
        source.path().clone(),
        target,
        copy_fingerprint(contents),
    )
    .unwrap()
}

fn copy_desired_set(desired: ResolvedFileCopy) -> ResolvedDesired {
    ResolvedDesired::new(ProfileId::parse("workstation").unwrap(), [desired]).unwrap()
}

fn begin_running_copy_action(
    locked: &mut LockedStateRepository,
    desired: &ResolvedDesired,
    action: PlannedFileCopyAction,
) -> ActionId {
    let action = PlannedResourceAction::FileCopy(action);
    let action_id = locked
        .begin_resource_actions(desired_hash(desired).unwrap(), &[action])
        .unwrap()[0]
        .clone();
    locked.mark_running(&action_id).unwrap();
    if locked
        .state()
        .active_operation()
        .unwrap()
        .action(&action_id)
        .unwrap()
        .temporary_staged()
        .is_some()
    {
        locked.mark_temporary_staged(&action_id).unwrap();
        locked.mark_publication_attempted(&action_id).unwrap();
    }
    action_id
}

fn commit_known_copy(workspace: &TestWorkspace, desired: ResolvedFileCopy) -> KnownFileCopy {
    let desired_set = copy_desired_set(desired.clone());
    let mut locked = workspace.repository().acquire_exclusive().unwrap();
    let action_id = begin_running_copy_action(
        &mut locked,
        &desired_set,
        PlannedFileCopyAction::Create {
            desired: desired.clone(),
        },
    );
    fs::write(
        desired.target_path(),
        fs::read(desired.source_path()).unwrap(),
    )
    .unwrap();
    locked.commit_succeeded(&action_id).unwrap();
    locked.close_finished_operation().unwrap();
    KnownFileCopy::from_resolved(&desired)
}

#[cfg(any(unix, windows))]
fn commit_known_link(workspace: &TestWorkspace) -> KnownResource {
    workspace.write("store/git/config", "old link\n");
    workspace
        .coordinator()
        .apply_create_link(&workspace.input(), |_| true)
        .unwrap();
    workspace
        .repository()
        .load()
        .unwrap()
        .known()
        .get_variant(&FullyQualifiedResourceId::parse("base/git-config").unwrap())
        .unwrap()
        .clone()
}

#[cfg(unix)]
fn create_test_file_link(source: &std::path::Path, target: &std::path::Path) {
    std::os::unix::fs::symlink(source, target).unwrap();
}

#[cfg(windows)]
fn create_test_file_link(source: &std::path::Path, target: &std::path::Path) {
    std::os::windows::fs::symlink_file(source, target).unwrap();
}

fn begin_running_effect_handoff(
    locked: &mut LockedStateRepository,
    old_effect: KnownResource,
    final_effect: ResolvedResource,
) -> Option<ResolvedPath> {
    let desired = ResolvedDesired::new(
        ProfileId::parse("workstation").unwrap(),
        [final_effect.clone()],
    )
    .unwrap();
    let action = PlannedResourceAction::ReplaceEffect(
        PlannedEffectHandoff::new(old_effect, final_effect).unwrap(),
    );
    let action_id = locked
        .begin_resource_actions(desired_hash(&desired).unwrap(), &[action])
        .unwrap()[0]
        .clone();
    let temporary = locked
        .state()
        .active_operation()
        .unwrap()
        .action(&action_id)
        .unwrap()
        .temporary_path()
        .cloned();
    locked.mark_running(&action_id).unwrap();
    if locked
        .state()
        .active_operation()
        .unwrap()
        .action(&action_id)
        .unwrap()
        .temporary_staged()
        .is_some()
    {
        locked.mark_temporary_staged(&action_id).unwrap();
    }
    locked.mark_publication_attempted(&action_id).unwrap();
    temporary
}

#[cfg(windows)]
fn begin_running_action(
    workspace: &TestWorkspace,
    resolved: &ResolvedApplyInput,
) -> (StateRepository, PlannedAction, RecordedAction) {
    let repository = workspace.repository();
    let mut locked = repository.acquire_exclusive().unwrap();
    let inspector = FileLinkInspector::new(workspace.path("home").as_path()).unwrap();
    let actual = inspector
        .inspect(resolved.desired(), locked.state().known())
        .unwrap();
    let action = plan(resolved.desired(), locked.state().known(), &actual).actions()[0].clone();
    let action_id = locked
        .begin_operation(desired_hash(resolved.desired()).unwrap(), &action)
        .unwrap();
    locked.mark_running(&action_id).unwrap();
    let recorded = locked
        .state()
        .active_operation()
        .unwrap()
        .action(&action_id)
        .unwrap()
        .clone();
    drop(locked);
    (repository, action, recorded)
}

#[cfg(windows)]
fn retained_token_executor(workspace: &TestWorkspace) -> FileLinkExecutor {
    FileLinkExecutor::new(workspace.path("home").as_path())
        .unwrap()
        .with_forced_capability_success_for_test()
}

#[cfg(unix)]
#[test]
fn multi_action_commit_failure_recovers_then_plans_current_declarations() {
    for fault in [
        CommitStage::CreateTemporary,
        CommitStage::WriteTemporary,
        CommitStage::FlushTemporary,
        CommitStage::ReopenAndValidate,
        CommitStage::ReplaceState,
        CommitStage::FlushDirectory,
    ] {
        let workspace = TestWorkspace::new();
        workspace.write("store/git/config", "source\n");
        let request = workspace.request(&[("a", "a"), ("b", "b"), ("c", "c")]);
        let failure = apply_request_with_hooks(
            &request,
            |_| true,
            |index, locked| {
                if index == 1 {
                    locked.fail_next_commit_at(fault);
                }
            },
        )
        .unwrap_err();
        assert_eq!(failure.stage, ApplyStage::Execution);
        assert_eq!(failure.committed.len(), 1);
        assert_eq!(
            fs::read_link(workspace.path("home/b")).unwrap(),
            workspace.path("store/git/config")
        );
        assert!(!workspace.path("home/c").exists());
        let state = workspace.repository().load().unwrap();
        assert!(state.active_operation().is_some());
        assert_eq!(
            failure.operation,
            Some(OperationOutcome::Retained(
                state.active_operation().unwrap().clone()
            ))
        );
        let affected = failure.affected_action.as_ref().unwrap();
        assert_eq!(affected.resource_id.as_str(), "base/b");
        assert_eq!(affected.kind, ActionKind::CreateLink);
        let recorded = state
            .active_operation()
            .unwrap()
            .action(affected.action_id.as_ref().unwrap())
            .unwrap();
        assert_eq!(
            recorded.status(),
            if fault == CommitStage::FlushDirectory {
                ActionStatus::Succeeded
            } else {
                ActionStatus::Running
            }
        );
        assert_eq!(
            failure.commit_failure,
            Some(if fault == CommitStage::FlushDirectory {
                CommitFailureEffect::ReplacedDurabilityUnconfirmed
            } else {
                CommitFailureEffect::PreviousStateRetained
            })
        );

        assert_eq!(
            state.known().resources().len(),
            if fault == CommitStage::FlushDirectory {
                2
            } else {
                1
            }
        );
        // Recovery happens despite invalid current input, then resolution fails.
        workspace.write("config/environment.yaml", "invalid");
        let failure =
            apply_request(&request, |_| panic!("invalid input cannot confirm")).unwrap_err();
        if fault != CommitStage::FlushDirectory {
            assert_eq!(failure.stage, ApplyStage::Recovery);
            assert_eq!(
                failure
                    .affected_action
                    .as_ref()
                    .unwrap()
                    .resource_id
                    .as_str(),
                "base/b"
            );
            let Some(OperationOutcome::Retained(operation)) = &failure.operation else {
                panic!("unfinished create must remain retained")
            };
            assert_eq!(
                operation
                    .actions()
                    .map(|(_, action)| action.status())
                    .collect::<Vec<_>>(),
                [
                    ActionStatus::Succeeded,
                    ActionStatus::Uncertain,
                    ActionStatus::Skipped
                ]
            );
            let recovered = workspace.repository().load().unwrap();
            assert_eq!(recovered.active_operation(), Some(operation));
            assert_eq!(recovered.known().resources().len(), 1);
            continue;
        }
        assert_eq!(failure.stage, ApplyStage::Resolution);
        assert!(failure.affected_action.is_none());
        assert!(failure.commit_failure.is_none());
        let Some(OperationOutcome::Closed(operation)) = &failure.operation else {
            panic!("recovered operation must be reported closed")
        };
        assert!(operation.can_close());
        assert_eq!(
            operation
                .actions()
                .map(|(_, action)| action.status())
                .collect::<Vec<_>>(),
            [
                ActionStatus::Succeeded,
                ActionStatus::Succeeded,
                ActionStatus::Failed
            ]
        );
        let recovered = workspace.repository().load().unwrap();
        assert!(recovered.active_operation().is_none());
        assert_eq!(recovered.known().resources().len(), 2);
        // Changed declarations must determine the next plan, never old pending c.
        let request = workspace.request(&[("a", "a"), ("b", "b"), ("d", "d")]);
        let report = apply_request(&request, |plan| {
            assert_eq!(
                plan.actions()
                    .iter()
                    .filter(|a| a.kind() == ActionKind::CreateLink)
                    .map(|a| a.resource_id().to_string())
                    .collect::<Vec<_>>(),
                ["base/d"]
            );
            true
        })
        .unwrap();
        assert!(matches!(report, ApplyReport::Applied { .. }));
        assert!(!workspace.path("home/c").exists());
    }
}

#[cfg(windows)]
#[test]
fn windows_recovery_keeps_an_interrupted_retained_token_create_uncertain() {
    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "source\n");
    let resolved = workspace.input();
    let (repository, action, _) = begin_running_action(&workspace, &resolved);
    let source = resolved
        .verified_sources()
        .get(action.resource_id())
        .unwrap();
    retained_token_executor(&workspace)
        .execute_create(&action, source)
        .unwrap();

    let mut locked = repository.acquire_exclusive().unwrap();
    assert!(reconcile_active_operation(&mut locked, workspace.path("home").as_path()).unwrap());
    let (_, recorded) = locked
        .state()
        .active_operation()
        .unwrap()
        .actions()
        .next()
        .unwrap();
    assert_eq!(recorded.status(), ActionStatus::Uncertain);
    assert!(locked.state().known().resources().next().is_none());
    assert_eq!(
        fs::read_link(workspace.path("home/.gitconfig")).unwrap(),
        workspace.path("store/git/config")
    );
}

#[cfg(windows)]
#[test]
fn windows_recovery_commits_retained_token_replace_remove_and_relocate() {
    let replacement = TestWorkspace::new();
    replacement.write("store/git/config", "old\n");
    replacement.write("store/git/replacement", "new\n");
    let mut coordinator = replacement.coordinator();
    coordinator.force_capability_success_for_test();
    coordinator
        .apply_create_link(&replacement.input(), |_| true)
        .unwrap();
    let resolved = replacement.replacement_input();
    let (repository, action, recorded) = begin_running_action(&replacement, &resolved);
    let source = resolved
        .verified_sources()
        .get(action.resource_id())
        .unwrap();
    retained_token_executor(&replacement)
        .execute_replace(&action, &recorded, source)
        .unwrap();
    let mut locked = repository.acquire_exclusive().unwrap();
    assert!(
        !reconcile_active_operation_with_retained_token_capability_for_test(
            &mut locked,
            replacement.path("home").as_path(),
        )
        .unwrap()
    );
    assert!(locked.state().active_operation().is_none());
    assert_eq!(
        locked
            .state()
            .known()
            .get(&FullyQualifiedResourceId::parse("base/git-config").unwrap())
            .unwrap()
            .source_path()
            .as_ref(),
        replacement.path("store/git/replacement").as_path()
    );

    let removal = TestWorkspace::new();
    removal.write("store/git/config", "source\n");
    let mut coordinator = removal.coordinator();
    coordinator.force_capability_success_for_test();
    coordinator
        .apply_create_link(&removal.input(), |_| true)
        .unwrap();
    let resolved = removal.stale_input();
    let (repository, action, _) = begin_running_action(&removal, &resolved);
    retained_token_executor(&removal)
        .execute_remove(&action)
        .unwrap();
    let mut locked = repository.acquire_exclusive().unwrap();
    assert!(!reconcile_active_operation(&mut locked, removal.path("home").as_path()).unwrap());
    assert!(locked.state().active_operation().is_none());
    assert!(locked.state().known().resources().next().is_none());

    let relocation = TestWorkspace::new();
    relocation.write("store/git/config", "source\n");
    fs::create_dir(relocation.path("home/.config")).unwrap();
    let mut coordinator = relocation.coordinator();
    coordinator.force_capability_success_for_test();
    coordinator
        .apply_create_link(&relocation.input(), |_| true)
        .unwrap();
    let resolved = relocation.relocation_input();
    let (repository, action, recorded) = begin_running_action(&relocation, &resolved);
    let source = resolved
        .verified_sources()
        .get(action.resource_id())
        .unwrap();
    retained_token_executor(&relocation)
        .execute_relocate(&action, &recorded, source)
        .unwrap();
    let mut locked = repository.acquire_exclusive().unwrap();
    assert!(!reconcile_active_operation(&mut locked, relocation.path("home").as_path()).unwrap());
    assert!(locked.state().active_operation().is_none());
    assert_eq!(
        locked
            .state()
            .known()
            .get(&FullyQualifiedResourceId::parse("base/git-config").unwrap())
            .unwrap()
            .target_path()
            .as_ref(),
        relocation.path("home/.config/gitconfig").as_path()
    );
}

#[cfg(unix)]
#[test]
fn native_create_unavailable_postobservation_stays_uncertain_during_recovery() {
    use crate::test_support::{ExecutionBoundary, on_execution_boundary};
    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "source");
    let resolved = workspace.input();
    let _hook = on_execution_boundary(ExecutionBoundary::BeforePostObservation, || {
        Err(std::io::Error::other("observation unavailable"))
    });
    let result = workspace
        .coordinator()
        .apply_create_link(&resolved, |_| true)
        .unwrap();
    assert!(matches!(result, CreateLinkApplyResult::Uncertain { .. }));
    let repository = workspace.repository();
    let state = repository.load().unwrap();
    assert!(state.known().resources().next().is_none());
    assert_eq!(
        state
            .active_operation()
            .unwrap()
            .actions()
            .next()
            .unwrap()
            .1
            .status(),
        ActionStatus::Uncertain
    );
    let mut locked = repository.acquire_exclusive().unwrap();
    assert!(reconcile_active_operation(&mut locked, &workspace.path("home")).unwrap());
    let (_, action) = locked
        .state()
        .active_operation()
        .unwrap()
        .actions()
        .next()
        .unwrap();
    assert_eq!(action.status(), ActionStatus::Uncertain);
    assert_eq!(locked.state().known().resources().count(), 0);
    assert!(
        fs::symlink_metadata(workspace.path("home/.gitconfig"))
            .unwrap()
            .is_symlink()
    );
}

#[cfg(unix)]
#[test]
fn native_create_before_commit_fault_stays_uncertain_during_recovery() {
    use crate::test_support::{ExecutionBoundary, on_execution_boundary};
    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "source");
    let resolved = workspace.input();
    let repository = workspace.repository();
    let target = workspace.path("home/.gitconfig");
    let mut hook = None;
    let result = workspace
        .coordinator()
        .apply_create_link_with_after_running(&resolved, |_| {
            hook = Some(on_execution_boundary(
                ExecutionBoundary::BeforeCommit,
                move || {
                    let state = repository.load().unwrap();
                    assert_eq!(
                        state
                            .active_operation()
                            .unwrap()
                            .actions()
                            .next()
                            .unwrap()
                            .1
                            .status(),
                        ActionStatus::Running
                    );
                    assert!(state.known().resources().next().is_none());
                    assert!(fs::symlink_metadata(target).unwrap().is_symlink());
                    Err(std::io::Error::other(
                        "injected before verified Known commit",
                    ))
                },
            ));
        });
    assert!(matches!(
        result,
        Err(ApplyError::State(StateRepositoryError::Commit(_)))
    ));
    let repository = workspace.repository();
    let state = repository.load().unwrap();
    assert!(state.known().resources().next().is_none());
    assert_eq!(
        state
            .active_operation()
            .unwrap()
            .actions()
            .next()
            .unwrap()
            .1
            .status(),
        ActionStatus::Running
    );
    let mut locked = repository.acquire_exclusive().unwrap();
    assert!(reconcile_active_operation(&mut locked, &workspace.path("home")).unwrap());
    let (_, action) = locked
        .state()
        .active_operation()
        .unwrap()
        .actions()
        .next()
        .unwrap();
    assert_eq!(action.status(), ActionStatus::Uncertain);
    assert_eq!(locked.state().known().resources().count(), 0);
    drop(hook);
}

#[test]
fn recovery_marks_an_unprovable_running_operation_uncertain_before_blocking_a_fresh_plan() {
    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "[user]\nname = Example\n");
    let resolved = workspace.input();
    let action = PlannedAction::create_link(resolved.desired().resources()[0].clone());
    let repository = workspace.repository();
    let mut locked = repository.acquire_exclusive().unwrap();
    let action_id = locked
        .begin_create_operation(desired_hash(resolved.desired()).unwrap(), &action)
        .unwrap();
    locked.mark_running(&action_id).unwrap();
    drop(locked);
    workspace.write("home/.gitconfig", "leave untouched\n");

    let error = workspace
        .coordinator()
        .apply_create_link(&resolved, |_| true)
        .unwrap_err();

    assert!(matches!(error, ApplyError::RecoveryRequired));
    assert_eq!(
        fs::read_to_string(workspace.path("home/.gitconfig")).unwrap(),
        "leave untouched\n"
    );
    let state = workspace.repository().load().unwrap();
    let operation = state.active_operation().unwrap();
    let (_, action) = operation.actions().next().unwrap();
    assert_eq!(action.status(), ActionStatus::Uncertain);
}

#[cfg(unix)]
#[test]
fn recovery_keeps_a_running_create_with_matching_link_uncertain() {
    use std::os::unix::fs::symlink;

    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "source\n");
    let resolved = workspace.input();
    let action = PlannedAction::create_link(resolved.desired().resources()[0].clone());
    let repository = workspace.repository();
    let mut locked = repository.acquire_exclusive().unwrap();
    let action_id = locked
        .begin_create_operation(desired_hash(resolved.desired()).unwrap(), &action)
        .unwrap();
    locked.mark_running(&action_id).unwrap();
    symlink(
        workspace.path("store/git/config"),
        workspace.path("home/.gitconfig"),
    )
    .unwrap();

    assert!(reconcile_active_operation(&mut locked, workspace.path("home").as_path()).unwrap());
    let (_, action) = locked
        .state()
        .active_operation()
        .unwrap()
        .actions()
        .next()
        .unwrap();
    assert_eq!(action.status(), ActionStatus::Uncertain);
    assert!(locked.state().known().resources().next().is_none());
}

#[cfg(unix)]
#[test]
fn recovery_commits_a_same_source_handoff_without_mutating_its_target() {
    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "source\n");
    workspace
        .coordinator()
        .apply_create_link(&workspace.input(), |_| true)
        .unwrap();
    let resolved = workspace.ownership_input("base/git-config-renamed", "git/config");
    let repository = workspace.repository();
    let mut locked = repository.acquire_exclusive().unwrap();
    let inspector = FileLinkInspector::new(workspace.path("home").as_path()).unwrap();
    let actual = inspector
        .inspect(resolved.desired(), locked.state().known())
        .unwrap();
    let action = plan(resolved.desired(), locked.state().known(), &actual).actions()[0].clone();
    let action_id = locked
        .begin_operation(desired_hash(resolved.desired()).unwrap(), &action)
        .unwrap();
    locked.mark_running(&action_id).unwrap();
    let before = fs::read_link(workspace.path("home/.gitconfig")).unwrap();

    assert!(!reconcile_active_operation(&mut locked, workspace.path("home").as_path()).unwrap());
    assert_eq!(
        fs::read_link(workspace.path("home/.gitconfig")).unwrap(),
        before
    );
    assert!(
        locked
            .state()
            .known()
            .get(&FullyQualifiedResourceId::parse("base/git-config").unwrap())
            .is_none()
    );
    assert!(
        locked
            .state()
            .known()
            .get(&FullyQualifiedResourceId::parse("base/git-config-renamed").unwrap())
            .is_some()
    );
    assert!(locked.state().active_operation().is_none());
}

#[cfg(unix)]
#[test]
fn a_corrected_uncertain_operation_recovers_before_apply_creates_a_fresh_plan() {
    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "source\n");
    let resolved = workspace.input();
    let action = PlannedAction::create_link(resolved.desired().resources()[0].clone());
    let repository = workspace.repository();
    let mut locked = repository.acquire_exclusive().unwrap();
    let action_id = locked
        .begin_create_operation(desired_hash(resolved.desired()).unwrap(), &action)
        .unwrap();
    locked.mark_running(&action_id).unwrap();
    let target = workspace.path("home/.gitconfig");
    fs::write(&target, "unmanaged interruption\n").unwrap();
    assert!(reconcile_active_operation(&mut locked, workspace.path("home").as_path()).unwrap());
    drop(locked);

    fs::remove_file(&target).unwrap();
    let result = workspace
        .coordinator()
        .apply_create_link(&resolved, |_| true)
        .unwrap();

    assert!(matches!(result, CreateLinkApplyResult::Applied { .. }));
    assert_eq!(
        fs::read_link(&target).unwrap(),
        workspace.path("store/git/config")
    );
    let state = repository.load().unwrap();
    assert!(state.active_operation().is_none());
    assert!(
        state
            .known()
            .get(&FullyQualifiedResourceId::parse("base/git-config").unwrap())
            .is_some()
    );
}

#[cfg(unix)]
#[test]
fn recovery_keeps_an_uncertain_create_with_matching_link_open() {
    use std::os::unix::fs::symlink;

    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "source\n");
    let resolved = workspace.input();
    let action = PlannedAction::create_link(resolved.desired().resources()[0].clone());
    let repository = workspace.repository();
    let mut locked = repository.acquire_exclusive().unwrap();
    let action_id = locked
        .begin_create_operation(desired_hash(resolved.desired()).unwrap(), &action)
        .unwrap();
    locked.mark_running(&action_id).unwrap();
    locked
        .mark_without_known(&action_id, ActionStatus::Uncertain)
        .unwrap();
    drop(locked);

    let persisted = repository.load().unwrap();
    let (_, action) = persisted
        .active_operation()
        .unwrap()
        .actions()
        .next()
        .unwrap();
    assert_eq!(action.status(), ActionStatus::Uncertain);
    assert_eq!(persisted.known().resources().len(), 0);

    symlink(
        workspace.path("store/git/config"),
        workspace.path("home/.gitconfig"),
    )
    .unwrap();
    let mut locked = repository.acquire_exclusive().unwrap();
    assert!(reconcile_active_operation(&mut locked, workspace.path("home").as_path()).unwrap());
    drop(locked);

    let persisted = repository.load().unwrap();
    let (_, action) = persisted
        .active_operation()
        .unwrap()
        .actions()
        .next()
        .unwrap();
    assert_eq!(action.status(), ActionStatus::Uncertain);
    assert!(persisted.known().resources().next().is_none());
}

#[test]
fn recovery_marks_running_actions_uncertain_when_the_home_cannot_be_inspected() {
    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "source\n");
    let resolved = workspace.input();
    let action = PlannedAction::create_link(resolved.desired().resources()[0].clone());
    let repository = workspace.repository();
    let mut locked = repository.acquire_exclusive().unwrap();
    let action_id = locked
        .begin_create_operation(desired_hash(resolved.desired()).unwrap(), &action)
        .unwrap();
    locked.mark_running(&action_id).unwrap();
    drop(locked);
    fs::rename(workspace.path("home"), workspace.path("unavailable-home")).unwrap();

    let error = workspace
        .coordinator()
        .apply_create_link(&resolved, |_| panic!("recovery must block planning"))
        .unwrap_err();

    assert!(matches!(error, ApplyError::RecoveryRequired));
    let state = repository.load().unwrap();
    let (_, action) = state.active_operation().unwrap().actions().next().unwrap();
    assert_eq!(action.status(), ActionStatus::Uncertain);
    assert_eq!(state.known().resources().len(), 0);
}

#[test]
fn recovery_skips_a_pending_action_without_mutating_known_state() {
    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "source\n");
    let resolved = workspace.input();
    let action = PlannedAction::create_link(resolved.desired().resources()[0].clone());
    let repository = workspace.repository();
    let mut locked = repository.acquire_exclusive().unwrap();
    locked
        .begin_create_operation(desired_hash(resolved.desired()).unwrap(), &action)
        .unwrap();

    assert!(!reconcile_active_operation(&mut locked, workspace.path("home").as_path()).unwrap());
    assert!(locked.state().active_operation().is_none());
    assert_eq!(locked.state().known().resources().len(), 0);
}

#[test]
fn recovery_marks_a_running_create_failed_when_its_precondition_still_holds() {
    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "source\n");
    let resolved = workspace.input();
    let action = PlannedAction::create_link(resolved.desired().resources()[0].clone());
    let repository = workspace.repository();
    let mut locked = repository.acquire_exclusive().unwrap();
    let action_id = locked
        .begin_create_operation(desired_hash(resolved.desired()).unwrap(), &action)
        .unwrap();
    locked.mark_running(&action_id).unwrap();

    assert!(!reconcile_active_operation(&mut locked, workspace.path("home").as_path()).unwrap());
    assert!(locked.state().active_operation().is_none());
    assert_eq!(locked.state().known().resources().len(), 0);
}

#[cfg(unix)]
#[test]
fn recovery_keeps_a_partial_relocation_uncertain() {
    use std::os::unix::fs::symlink;

    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "source\n");
    workspace
        .coordinator()
        .apply_create_link(&workspace.input(), |_| true)
        .unwrap();
    fs::create_dir(workspace.path("home/.config")).unwrap();
    let resolved = workspace.relocation_input();
    let repository = workspace.repository();
    let mut locked = repository.acquire_exclusive().unwrap();
    let inspector = FileLinkInspector::new(workspace.path("home").as_path()).unwrap();
    let actual = inspector
        .inspect(resolved.desired(), locked.state().known())
        .unwrap();
    let action = plan(resolved.desired(), locked.state().known(), &actual).actions()[0].clone();
    let action_id = locked
        .begin_operation(desired_hash(resolved.desired()).unwrap(), &action)
        .unwrap();
    locked.mark_running(&action_id).unwrap();
    symlink(
        workspace.path("store/git/config"),
        workspace.path("home/.config/gitconfig"),
    )
    .unwrap();

    assert!(reconcile_active_operation(&mut locked, workspace.path("home").as_path()).unwrap());
    let (_, action) = locked
        .state()
        .active_operation()
        .unwrap()
        .actions()
        .next()
        .unwrap();
    assert_eq!(action.status(), ActionStatus::Uncertain);
    assert!(
        locked
            .state()
            .known()
            .get(&FullyQualifiedResourceId::parse("base/git-config").unwrap())
            .is_some()
    );
}

#[cfg(unix)]
#[test]
fn recovery_removes_only_the_recorded_expected_replacement_temporary() {
    use std::os::unix::fs::symlink;

    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "old\n");
    workspace.write("store/git/replacement", "new\n");
    workspace
        .coordinator()
        .apply_create_link(&workspace.input(), |_| true)
        .unwrap();
    let resolved = workspace.replacement_input();
    let repository = workspace.repository();
    let mut locked = repository.acquire_exclusive().unwrap();
    let inspector = FileLinkInspector::new(workspace.path("home").as_path()).unwrap();
    let actual = inspector
        .inspect(resolved.desired(), locked.state().known())
        .unwrap();
    let action = plan(resolved.desired(), locked.state().known(), &actual).actions()[0].clone();
    let action_id = locked
        .begin_operation(desired_hash(resolved.desired()).unwrap(), &action)
        .unwrap();
    let temporary_path = locked
        .state()
        .active_operation()
        .unwrap()
        .actions()
        .next()
        .unwrap()
        .1
        .replacement_facts()
        .unwrap()
        .temporary_path()
        .clone();
    locked.mark_running(&action_id).unwrap();
    symlink(
        workspace.path("store/git/replacement"),
        temporary_path.as_path(),
    )
    .unwrap();

    assert!(!reconcile_active_operation(&mut locked, workspace.path("home").as_path()).unwrap());
    assert!(fs::symlink_metadata(temporary_path.as_path()).is_err());
    assert!(
        locked
            .state()
            .known()
            .get(&FullyQualifiedResourceId::parse("base/git-config").unwrap())
            .is_some()
    );
    assert!(locked.state().active_operation().is_none());
}

#[cfg(unix)]
#[test]
fn recovery_keeps_a_replacement_with_an_unexpected_temporary_entry_uncertain() {
    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "old\n");
    workspace.write("store/git/replacement", "new\n");
    workspace
        .coordinator()
        .apply_create_link(&workspace.input(), |_| true)
        .unwrap();
    let resolved = workspace.replacement_input();
    let repository = workspace.repository();
    let mut locked = repository.acquire_exclusive().unwrap();
    let inspector = FileLinkInspector::new(workspace.path("home").as_path()).unwrap();
    let actual = inspector
        .inspect(resolved.desired(), locked.state().known())
        .unwrap();
    let action = plan(resolved.desired(), locked.state().known(), &actual).actions()[0].clone();
    let action_id = locked
        .begin_operation(desired_hash(resolved.desired()).unwrap(), &action)
        .unwrap();
    let temporary_path = locked
        .state()
        .active_operation()
        .unwrap()
        .actions()
        .next()
        .unwrap()
        .1
        .replacement_facts()
        .unwrap()
        .temporary_path()
        .clone();
    locked.mark_running(&action_id).unwrap();
    fs::write(temporary_path.as_path(), "unmanaged temporary entry\n").unwrap();

    assert!(reconcile_active_operation(&mut locked, workspace.path("home").as_path()).unwrap());
    let (_, action) = locked
        .state()
        .active_operation()
        .unwrap()
        .actions()
        .next()
        .unwrap();
    assert_eq!(action.status(), ActionStatus::Uncertain);
    assert_eq!(
        fs::read_to_string(temporary_path.as_path()).unwrap(),
        "unmanaged temporary entry\n"
    );
}

#[cfg(unix)]
#[test]
fn recovery_marks_a_running_changed_source_ownership_handoff_failed() {
    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "old\n");
    workspace.write("store/git/replacement", "new\n");
    workspace
        .coordinator()
        .apply_create_link(&workspace.input(), |_| true)
        .unwrap();
    let resolved = workspace.ownership_input("base/git-config-renamed", "git/replacement");
    let repository = workspace.repository();
    let mut locked = repository.acquire_exclusive().unwrap();
    let inspector = FileLinkInspector::new(workspace.path("home").as_path()).unwrap();
    let actual = inspector
        .inspect(resolved.desired(), locked.state().known())
        .unwrap();
    let action = plan(resolved.desired(), locked.state().known(), &actual).actions()[0].clone();
    assert_eq!(action.kind(), ActionKind::ReplaceOwnership);
    let action_id = locked
        .begin_operation(desired_hash(resolved.desired()).unwrap(), &action)
        .unwrap();
    locked.mark_running(&action_id).unwrap();

    assert!(!reconcile_active_operation(&mut locked, workspace.path("home").as_path()).unwrap());
    assert!(locked.state().active_operation().is_none());
    assert!(
        locked
            .state()
            .known()
            .get(&FullyQualifiedResourceId::parse("base/git-config").unwrap())
            .is_some()
    );
    assert!(
        locked
            .state()
            .known()
            .get(&FullyQualifiedResourceId::parse("base/git-config-renamed").unwrap())
            .is_none()
    );
}

#[cfg(unix)]
#[test]
fn file_recovery_keeps_skipped_successor_after_uncertain_remove_succeeds() {
    use crate::domain::known::KnownFileLink;
    use crate::state::operation::SkipReason;
    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "source");
    let source = workspace.path("store/git/config");
    let targets = [workspace.path("home/first"), workspace.path("home/second")];
    let resolved = targets
        .iter()
        .zip(["base/first", "base/second"])
        .map(|(target, id)| {
            crate::domain::file_link::ResolvedFileLink::new(
                FullyQualifiedResourceId::parse(id).unwrap(),
                ResolvedPath::new(&source).unwrap(),
                ResolvedPath::new(target).unwrap(),
            )
            .unwrap()
        })
        .collect::<Vec<_>>();
    let repository = workspace.repository();
    let mut locked = repository.acquire_exclusive().unwrap();
    let hash = desired_hash(workspace.stale_input().desired()).unwrap();
    let creates = resolved
        .iter()
        .map(|resource| PlannedAction::create_link(resource.clone()).into())
        .collect::<Vec<_>>();
    let ids = locked
        .begin_resource_actions(hash.clone(), &creates)
        .unwrap();
    for (id, target) in ids.iter().zip(&targets) {
        locked.mark_running(id).unwrap();
        std::os::unix::fs::symlink(source.as_path(), target.as_path()).unwrap();
        locked.commit_succeeded(id).unwrap();
    }
    locked.close_finished_operation().unwrap();

    let removes = resolved
        .iter()
        .map(|resource| PlannedAction::remove_link(KnownFileLink::from_resolved(resource)).into())
        .collect::<Vec<_>>();
    let ids = locked.begin_resource_actions(hash, &removes).unwrap();
    let (first, second) = (&ids[0], &ids[1]);
    locked.mark_running(first).unwrap();
    locked
        .mark_without_known(first, ActionStatus::Uncertain)
        .unwrap();
    locked
        .mark_skipped(
            second,
            SkipReason::GlobalAbort {
                initiating_action_id: first.clone(),
            },
        )
        .unwrap();
    drop(locked);
    fs::remove_file(targets[0].as_path()).unwrap();

    let mut locked = repository.acquire_exclusive().unwrap();
    assert!(!reconcile_active_operation(&mut locked, workspace.path("home").as_path()).unwrap());
    assert!(locked.state().active_operation().is_none());
    assert!(
        locked
            .state()
            .known()
            .get(resolved[0].resource_id())
            .is_none()
    );
    assert!(
        locked
            .state()
            .known()
            .get(resolved[1].resource_id())
            .is_some()
    );
    assert!(targets[1].as_path().is_symlink());
}

#[cfg(unix)]
#[test]
fn recovery_commits_or_fails_remove_link_from_its_recorded_conditions() {
    let successful = TestWorkspace::new();
    successful.write("store/git/config", "source\n");
    successful
        .coordinator()
        .apply_create_link(&successful.input(), |_| true)
        .unwrap();
    let repository = successful.repository();
    let mut locked = repository.acquire_exclusive().unwrap();
    let inspector = FileLinkInspector::new(successful.path("home").as_path()).unwrap();
    let actual = inspector
        .inspect(successful.stale_input().desired(), locked.state().known())
        .unwrap();
    let action = plan(
        successful.stale_input().desired(),
        locked.state().known(),
        &actual,
    )
    .actions()[0]
        .clone();
    assert_eq!(action.kind(), ActionKind::RemoveLink);
    let action_id = locked
        .begin_operation(
            desired_hash(successful.stale_input().desired()).unwrap(),
            &action,
        )
        .unwrap();
    locked.mark_running(&action_id).unwrap();
    fs::remove_file(successful.path("home/.gitconfig")).unwrap();
    assert!(!reconcile_active_operation(&mut locked, successful.path("home").as_path()).unwrap());
    assert!(locked.state().active_operation().is_none());
    assert_eq!(locked.state().known().resources().len(), 0);

    let failed = TestWorkspace::new();
    failed.write("store/git/config", "source\n");
    failed
        .coordinator()
        .apply_create_link(&failed.input(), |_| true)
        .unwrap();
    let repository = failed.repository();
    let mut locked = repository.acquire_exclusive().unwrap();
    let inspector = FileLinkInspector::new(failed.path("home").as_path()).unwrap();
    let actual = inspector
        .inspect(failed.stale_input().desired(), locked.state().known())
        .unwrap();
    let action = plan(
        failed.stale_input().desired(),
        locked.state().known(),
        &actual,
    )
    .actions()[0]
        .clone();
    let action_id = locked
        .begin_operation(
            desired_hash(failed.stale_input().desired()).unwrap(),
            &action,
        )
        .unwrap();
    locked.mark_running(&action_id).unwrap();
    assert!(!reconcile_active_operation(&mut locked, failed.path("home").as_path()).unwrap());
    assert!(locked.state().active_operation().is_none());
    assert!(
        locked
            .state()
            .known()
            .get(&FullyQualifiedResourceId::parse("base/git-config").unwrap())
            .is_some()
    );
}

#[cfg(unix)]
#[test]
fn recovery_commits_forget_missing_and_keeps_a_lost_precondition_uncertain() {
    use std::os::unix::fs::symlink;

    let successful = TestWorkspace::new();
    successful.write("store/git/config", "source\n");
    successful
        .coordinator()
        .apply_create_link(&successful.input(), |_| true)
        .unwrap();
    fs::remove_file(successful.path("home/.gitconfig")).unwrap();
    let repository = successful.repository();
    let mut locked = repository.acquire_exclusive().unwrap();
    let inspector = FileLinkInspector::new(successful.path("home").as_path()).unwrap();
    let actual = inspector
        .inspect(successful.stale_input().desired(), locked.state().known())
        .unwrap();
    let action = plan(
        successful.stale_input().desired(),
        locked.state().known(),
        &actual,
    )
    .actions()[0]
        .clone();
    assert_eq!(action.kind(), ActionKind::ForgetMissing);
    let action_id = locked
        .begin_operation(
            desired_hash(successful.stale_input().desired()).unwrap(),
            &action,
        )
        .unwrap();
    locked.mark_running(&action_id).unwrap();
    assert!(!reconcile_active_operation(&mut locked, successful.path("home").as_path()).unwrap());
    assert!(locked.state().active_operation().is_none());
    assert_eq!(locked.state().known().resources().len(), 0);

    let interrupted = TestWorkspace::new();
    interrupted.write("store/git/config", "source\n");
    interrupted
        .coordinator()
        .apply_create_link(&interrupted.input(), |_| true)
        .unwrap();
    fs::remove_file(interrupted.path("home/.gitconfig")).unwrap();
    let repository = interrupted.repository();
    let mut locked = repository.acquire_exclusive().unwrap();
    let inspector = FileLinkInspector::new(interrupted.path("home").as_path()).unwrap();
    let actual = inspector
        .inspect(interrupted.stale_input().desired(), locked.state().known())
        .unwrap();
    let action = plan(
        interrupted.stale_input().desired(),
        locked.state().known(),
        &actual,
    )
    .actions()[0]
        .clone();
    let action_id = locked
        .begin_operation(
            desired_hash(interrupted.stale_input().desired()).unwrap(),
            &action,
        )
        .unwrap();
    locked.mark_running(&action_id).unwrap();
    symlink(
        interrupted.path("store/git/config"),
        interrupted.path("home/.gitconfig"),
    )
    .unwrap();
    assert!(reconcile_active_operation(&mut locked, interrupted.path("home").as_path()).unwrap());
    let (_, action) = locked
        .state()
        .active_operation()
        .unwrap()
        .actions()
        .next()
        .unwrap();
    assert_eq!(action.status(), ActionStatus::Uncertain);
}

#[cfg(unix)]
#[test]
fn recovery_commits_or_fails_replace_link_from_its_recorded_conditions() {
    use std::os::unix::fs::symlink;

    let successful = TestWorkspace::new();
    successful.write("store/git/config", "old\n");
    successful.write("store/git/replacement", "new\n");
    successful
        .coordinator()
        .apply_create_link(&successful.input(), |_| true)
        .unwrap();
    let resolved = successful.replacement_input();
    let repository = successful.repository();
    let mut locked = repository.acquire_exclusive().unwrap();
    let inspector = FileLinkInspector::new(successful.path("home").as_path()).unwrap();
    let actual = inspector
        .inspect(resolved.desired(), locked.state().known())
        .unwrap();
    let action = plan(resolved.desired(), locked.state().known(), &actual).actions()[0].clone();
    assert_eq!(action.kind(), ActionKind::ReplaceLink);
    let action_id = locked
        .begin_operation(desired_hash(resolved.desired()).unwrap(), &action)
        .unwrap();
    locked.mark_running(&action_id).unwrap();
    fs::remove_file(successful.path("home/.gitconfig")).unwrap();
    symlink(
        successful.path("store/git/replacement"),
        successful.path("home/.gitconfig"),
    )
    .unwrap();
    assert!(!reconcile_active_operation(&mut locked, successful.path("home").as_path()).unwrap());
    assert!(locked.state().active_operation().is_none());
    assert_eq!(
        locked
            .state()
            .known()
            .get(&FullyQualifiedResourceId::parse("base/git-config").unwrap())
            .unwrap()
            .source_path()
            .as_ref(),
        successful.path("store/git/replacement").as_path()
    );

    let failed = TestWorkspace::new();
    failed.write("store/git/config", "old\n");
    failed.write("store/git/replacement", "new\n");
    failed
        .coordinator()
        .apply_create_link(&failed.input(), |_| true)
        .unwrap();
    let resolved = failed.replacement_input();
    let repository = failed.repository();
    let mut locked = repository.acquire_exclusive().unwrap();
    let inspector = FileLinkInspector::new(failed.path("home").as_path()).unwrap();
    let actual = inspector
        .inspect(resolved.desired(), locked.state().known())
        .unwrap();
    let action = plan(resolved.desired(), locked.state().known(), &actual).actions()[0].clone();
    let action_id = locked
        .begin_operation(desired_hash(resolved.desired()).unwrap(), &action)
        .unwrap();
    locked.mark_running(&action_id).unwrap();
    assert!(!reconcile_active_operation(&mut locked, failed.path("home").as_path()).unwrap());
    assert!(locked.state().active_operation().is_none());
    assert_eq!(
        locked
            .state()
            .known()
            .get(&FullyQualifiedResourceId::parse("base/git-config").unwrap())
            .unwrap()
            .source_path()
            .as_ref(),
        failed.path("store/git/config").as_path()
    );
}

#[cfg(unix)]
#[test]
fn recovery_commits_or_fails_relocation_from_its_recorded_conditions() {
    use std::os::unix::fs::symlink;

    let successful = TestWorkspace::new();
    successful.write("store/git/config", "source\n");
    successful
        .coordinator()
        .apply_create_link(&successful.input(), |_| true)
        .unwrap();
    fs::create_dir(successful.path("home/.config")).unwrap();
    let resolved = successful.relocation_input();
    let repository = successful.repository();
    let mut locked = repository.acquire_exclusive().unwrap();
    let inspector = FileLinkInspector::new(successful.path("home").as_path()).unwrap();
    let actual = inspector
        .inspect(resolved.desired(), locked.state().known())
        .unwrap();
    let action = plan(resolved.desired(), locked.state().known(), &actual).actions()[0].clone();
    assert_eq!(action.kind(), ActionKind::RelocateLink);
    let action_id = locked
        .begin_operation(desired_hash(resolved.desired()).unwrap(), &action)
        .unwrap();
    locked.mark_running(&action_id).unwrap();
    fs::remove_file(successful.path("home/.gitconfig")).unwrap();
    symlink(
        successful.path("store/git/config"),
        successful.path("home/.config/gitconfig"),
    )
    .unwrap();
    assert!(!reconcile_active_operation(&mut locked, successful.path("home").as_path()).unwrap());
    assert!(locked.state().active_operation().is_none());
    assert_eq!(
        locked
            .state()
            .known()
            .get(&FullyQualifiedResourceId::parse("base/git-config").unwrap())
            .unwrap()
            .target_path()
            .as_ref(),
        successful.path("home/.config/gitconfig").as_path()
    );

    let failed = TestWorkspace::new();
    failed.write("store/git/config", "source\n");
    failed
        .coordinator()
        .apply_create_link(&failed.input(), |_| true)
        .unwrap();
    fs::create_dir(failed.path("home/.config")).unwrap();
    let resolved = failed.relocation_input();
    let repository = failed.repository();
    let mut locked = repository.acquire_exclusive().unwrap();
    let inspector = FileLinkInspector::new(failed.path("home").as_path()).unwrap();
    let actual = inspector
        .inspect(resolved.desired(), locked.state().known())
        .unwrap();
    let action = plan(resolved.desired(), locked.state().known(), &actual).actions()[0].clone();
    let action_id = locked
        .begin_operation(desired_hash(resolved.desired()).unwrap(), &action)
        .unwrap();
    locked.mark_running(&action_id).unwrap();
    assert!(!reconcile_active_operation(&mut locked, failed.path("home").as_path()).unwrap());
    assert!(locked.state().active_operation().is_none());
    assert_eq!(
        locked
            .state()
            .known()
            .get(&FullyQualifiedResourceId::parse("base/git-config").unwrap())
            .unwrap()
            .target_path()
            .as_ref(),
        failed.path("home/.gitconfig").as_path()
    );
}

#[cfg(unix)]
#[test]
fn recovery_preserves_a_running_action_when_its_state_commit_fails() {
    use std::os::unix::fs::symlink;

    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "source\n");
    let resolved = workspace.input();
    let action = PlannedAction::create_link(resolved.desired().resources()[0].clone());
    let repository = workspace.repository();
    let mut locked = repository.acquire_exclusive().unwrap();
    let action_id = locked
        .begin_create_operation(desired_hash(resolved.desired()).unwrap(), &action)
        .unwrap();
    locked.mark_running(&action_id).unwrap();
    symlink(
        workspace.path("store/git/config"),
        workspace.path("home/.gitconfig"),
    )
    .unwrap();
    locked.fail_next_commit_at(CommitStage::CreateTemporary);

    let error =
        reconcile_active_operation(&mut locked, workspace.path("home").as_path()).unwrap_err();
    assert!(matches!(
        error,
        ApplyError::State(StateRepositoryError::Commit(CommitError::Injected {
            stage: CommitStage::CreateTemporary
        }))
    ));
    let (_, action) = locked
        .state()
        .active_operation()
        .unwrap()
        .actions()
        .next()
        .unwrap();
    assert_eq!(action.status(), ActionStatus::Running);
    assert_eq!(locked.state().known().resources().len(), 0);
    drop(locked);
    let persisted = repository.load().unwrap();
    let (_, action) = persisted
        .active_operation()
        .unwrap()
        .actions()
        .next()
        .unwrap();
    assert_eq!(action.status(), ActionStatus::Running);
    assert_eq!(persisted.known().resources().len(), 0);
}

#[test]
fn recovery_keeps_matching_final_copy_create_uncertain_without_known_update() {
    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "copy source\n");
    let source = workspace.verified_source();
    let resource_id = FullyQualifiedResourceId::parse("base/git-config").unwrap();
    let target = ResolvedPath::new(workspace.path("home/.gitconfig")).unwrap();
    let mut hasher = Sha256::new();
    hasher.update(b"copy source\n");
    let fingerprint = ContentFingerprint::parse(format!("sha256:{:x}", hasher.finalize())).unwrap();
    let desired = ResolvedFileCopy::new(
        resource_id.clone(),
        source.path().clone(),
        target.clone(),
        fingerprint,
    )
    .unwrap();
    let desired_set =
        ResolvedDesired::new(ProfileId::parse("workstation").unwrap(), [desired.clone()]).unwrap();
    let action = PlannedResourceAction::FileCopy(PlannedFileCopyAction::Create { desired });
    let repository = workspace.repository();
    let mut locked = repository.acquire_exclusive().unwrap();
    let action_id = locked
        .begin_resource_actions(desired_hash(&desired_set).unwrap(), &[action])
        .unwrap()[0]
        .clone();
    locked.mark_running(&action_id).unwrap();
    fs::write(&target, b"copy source\n").unwrap();

    assert!(reconcile_active_operation(&mut locked, workspace.path("home").as_path()).unwrap());
    let (_, recorded) = locked
        .state()
        .active_operation()
        .unwrap()
        .actions()
        .next()
        .unwrap();
    assert_eq!(recorded.status(), ActionStatus::Uncertain);
    assert!(locked.state().known().get_variant(&resource_id).is_none());
    assert!(fs::symlink_metadata(target).is_ok());
}

#[cfg(unix)]
#[test]
fn recovery_cleans_an_exact_copy_temporary_then_fails_and_keeps_old_known() {
    let workspace = TestWorkspace::new();
    let resource_id = FullyQualifiedResourceId::parse("base/git-config").unwrap();
    let target = ResolvedPath::new(workspace.path("home/.gitconfig")).unwrap();
    let old = copy_desired(
        &workspace,
        resource_id.clone(),
        "store/git/old",
        target.clone(),
        b"old\n",
    );
    let previous = commit_known_copy(&workspace, old);
    let desired = copy_desired(
        &workspace,
        resource_id.clone(),
        "store/git/new",
        target,
        b"new\n",
    );
    let desired_set = copy_desired_set(desired.clone());
    let mut locked = workspace.repository().acquire_exclusive().unwrap();
    begin_running_copy_action(
        &mut locked,
        &desired_set,
        PlannedFileCopyAction::Replace {
            desired: desired.clone(),
            previous: previous.clone(),
        },
    );
    let temporary = locked
        .state()
        .active_operation()
        .unwrap()
        .actions()
        .next()
        .unwrap()
        .1
        .temporary_path()
        .unwrap()
        .clone();
    fs::write(&temporary, b"new\n").unwrap();

    assert!(!reconcile_active_operation(&mut locked, workspace.path("home").as_path()).unwrap());
    assert!(fs::symlink_metadata(temporary).is_err());
    assert_eq!(
        locked.state().known().get_variant(&resource_id),
        Some(&KnownResource::FileCopy(previous))
    );
    assert!(locked.state().active_operation().is_none());
}

#[cfg(unix)]
#[test]
fn recovery_leaves_an_unrecorded_copy_temporary_and_fails_with_the_old_effect() {
    let workspace = TestWorkspace::new();
    let resource_id = FullyQualifiedResourceId::parse("base/git-config").unwrap();
    let target = ResolvedPath::new(workspace.path("home/.gitconfig")).unwrap();
    let old = copy_desired(
        &workspace,
        resource_id.clone(),
        "store/git/old",
        target.clone(),
        b"old\n",
    );
    let previous = commit_known_copy(&workspace, old);
    let desired = copy_desired(
        &workspace,
        resource_id.clone(),
        "store/git/new",
        target,
        b"new\n",
    );
    let desired_set = copy_desired_set(desired.clone());
    let action = PlannedResourceAction::FileCopy(PlannedFileCopyAction::Replace {
        desired,
        previous: previous.clone(),
    });
    let mut locked = workspace.repository().acquire_exclusive().unwrap();
    let action_id = locked
        .begin_resource_actions(desired_hash(&desired_set).unwrap(), &[action])
        .unwrap()[0]
        .clone();
    locked.mark_running(&action_id).unwrap();
    let temporary = locked
        .state()
        .active_operation()
        .unwrap()
        .action(&action_id)
        .unwrap()
        .temporary_path()
        .unwrap()
        .clone();
    fs::write(&temporary, b"new\n").unwrap();

    assert!(!reconcile_active_operation(&mut locked, workspace.path("home").as_path()).unwrap());
    assert_eq!(fs::read(&temporary).unwrap(), b"new\n");
    assert_eq!(
        locked.state().known().get_variant(&resource_id),
        Some(&KnownResource::FileCopy(previous))
    );
    assert!(locked.state().active_operation().is_none());
}

#[cfg(windows)]
#[test]
fn windows_recovery_cleans_an_exact_staged_copy_temporary_and_keeps_old_known() {
    let workspace = TestWorkspace::new();
    let resource_id = FullyQualifiedResourceId::parse("base/git-config").unwrap();
    let target = ResolvedPath::new(workspace.path("home/.gitconfig")).unwrap();
    let old = copy_desired(
        &workspace,
        resource_id.clone(),
        "store/git/old",
        target.clone(),
        b"old\n",
    );
    let previous = commit_known_copy(&workspace, old);
    let desired = copy_desired(
        &workspace,
        resource_id.clone(),
        "store/git/new",
        target,
        b"new\n",
    );
    let desired_set = copy_desired_set(desired.clone());
    let mut locked = workspace.repository().acquire_exclusive().unwrap();
    begin_running_copy_action(
        &mut locked,
        &desired_set,
        PlannedFileCopyAction::Replace {
            desired,
            previous: previous.clone(),
        },
    );
    let temporary = locked
        .state()
        .active_operation()
        .unwrap()
        .actions()
        .next()
        .unwrap()
        .1
        .temporary_path()
        .unwrap()
        .clone();
    fs::write(&temporary, b"new\n").unwrap();

    assert!(!reconcile_active_operation(&mut locked, workspace.path("home").as_path()).unwrap());
    assert!(fs::symlink_metadata(&temporary).is_err());
    assert_eq!(
        locked.state().known().get_variant(&resource_id),
        Some(&KnownResource::FileCopy(previous))
    );
    assert!(locked.state().active_operation().is_none());
}

#[test]
fn recovery_commits_or_fails_copy_replacement_from_recorded_conditions() {
    let successful = TestWorkspace::new();
    let resource_id = FullyQualifiedResourceId::parse("base/git-config").unwrap();
    let target = ResolvedPath::new(successful.path("home/.gitconfig")).unwrap();
    let old = copy_desired(
        &successful,
        resource_id.clone(),
        "store/git/old",
        target.clone(),
        b"old\n",
    );
    let previous = commit_known_copy(&successful, old);
    let desired = copy_desired(
        &successful,
        resource_id.clone(),
        "store/git/new",
        target,
        b"new\n",
    );
    let desired_set = copy_desired_set(desired.clone());
    let mut locked = successful.repository().acquire_exclusive().unwrap();
    begin_running_copy_action(
        &mut locked,
        &desired_set,
        PlannedFileCopyAction::Replace {
            desired: desired.clone(),
            previous,
        },
    );
    fs::write(desired.target_path(), b"new\n").unwrap();

    assert!(!reconcile_active_operation(&mut locked, successful.path("home").as_path()).unwrap());
    assert!(locked.state().active_operation().is_none());
    assert_eq!(
        locked.state().known().get_variant(&resource_id),
        Some(&KnownResource::FileCopy(KnownFileCopy::from_resolved(
            &desired
        )))
    );

    let failed = TestWorkspace::new();
    let target = ResolvedPath::new(failed.path("home/.gitconfig")).unwrap();
    let old = copy_desired(
        &failed,
        resource_id.clone(),
        "store/git/old",
        target.clone(),
        b"old\n",
    );
    let previous = commit_known_copy(&failed, old);
    let desired = copy_desired(
        &failed,
        resource_id.clone(),
        "store/git/new",
        target,
        b"new\n",
    );
    let desired_set = copy_desired_set(desired.clone());
    let mut locked = failed.repository().acquire_exclusive().unwrap();
    begin_running_copy_action(
        &mut locked,
        &desired_set,
        PlannedFileCopyAction::Replace {
            desired,
            previous: previous.clone(),
        },
    );

    assert!(!reconcile_active_operation(&mut locked, failed.path("home").as_path()).unwrap());
    assert!(locked.state().active_operation().is_none());
    assert_eq!(
        locked.state().known().get_variant(&resource_id),
        Some(&KnownResource::FileCopy(previous))
    );
}

#[test]
fn recovery_keeps_a_final_copy_uncertain_without_publication_attempted() {
    let workspace = TestWorkspace::new();
    let resource_id = FullyQualifiedResourceId::parse("base/git-config").unwrap();
    let target = ResolvedPath::new(workspace.path("home/.gitconfig")).unwrap();
    let old = copy_desired(
        &workspace,
        resource_id.clone(),
        "store/git/old",
        target.clone(),
        b"old\n",
    );
    let previous = commit_known_copy(&workspace, old);
    let desired = copy_desired(&workspace, resource_id, "store/git/new", target, b"new\n");
    let desired_set = copy_desired_set(desired.clone());
    let action = PlannedResourceAction::FileCopy(PlannedFileCopyAction::Replace {
        desired: desired.clone(),
        previous,
    });
    let mut locked = workspace.repository().acquire_exclusive().unwrap();
    let action_id = locked
        .begin_resource_actions(desired_hash(&desired_set).unwrap(), &[action])
        .unwrap()[0]
        .clone();
    locked.mark_running(&action_id).unwrap();
    fs::write(desired.target_path(), b"new\n").unwrap();

    assert!(reconcile_active_operation(&mut locked, workspace.path("home").as_path()).unwrap());
    let recorded = locked
        .state()
        .active_operation()
        .unwrap()
        .action(&action_id)
        .unwrap();
    assert_eq!(recorded.status(), ActionStatus::Uncertain);
    assert_eq!(recorded.publication_attempted(), Some(false));
}

#[test]
fn recovery_preserves_copy_replacement_until_a_failed_known_commit_can_be_retried() {
    let workspace = TestWorkspace::new();
    let resource_id = FullyQualifiedResourceId::parse("base/git-config").unwrap();
    let target = ResolvedPath::new(workspace.path("home/.gitconfig")).unwrap();
    let old = copy_desired(
        &workspace,
        resource_id.clone(),
        "store/git/old",
        target.clone(),
        b"old\n",
    );
    let previous = commit_known_copy(&workspace, old);
    let desired = copy_desired(
        &workspace,
        resource_id.clone(),
        "store/git/new",
        target,
        b"new\n",
    );
    let desired_set = copy_desired_set(desired.clone());
    let mut locked = workspace.repository().acquire_exclusive().unwrap();
    begin_running_copy_action(
        &mut locked,
        &desired_set,
        PlannedFileCopyAction::Replace {
            desired: desired.clone(),
            previous: previous.clone(),
        },
    );
    fs::write(desired.target_path(), b"new\n").unwrap();
    locked.fail_next_commit_at(CommitStage::CreateTemporary);

    assert!(matches!(
        reconcile_active_operation(&mut locked, workspace.path("home").as_path()),
        Err(ApplyError::State(StateRepositoryError::Commit(
            CommitError::Injected {
                stage: CommitStage::CreateTemporary
            }
        )))
    ));
    let (_, action) = locked
        .state()
        .active_operation()
        .unwrap()
        .actions()
        .next()
        .unwrap();
    assert_eq!(action.status(), ActionStatus::Running);
    assert_eq!(
        locked.state().known().get_variant(&resource_id),
        Some(&KnownResource::FileCopy(previous))
    );

    assert!(!reconcile_active_operation(&mut locked, workspace.path("home").as_path()).unwrap());
    assert!(locked.state().active_operation().is_none());
    assert_eq!(
        locked.state().known().get_variant(&resource_id),
        Some(&KnownResource::FileCopy(KnownFileCopy::from_resolved(
            &desired
        )))
    );
}

#[test]
fn recovery_keeps_copy_with_retained_or_unexpected_temporary_uncertain() {
    let workspace = TestWorkspace::new();
    let resource_id = FullyQualifiedResourceId::parse("base/git-config").unwrap();
    let target = ResolvedPath::new(workspace.path("home/.gitconfig")).unwrap();
    let old = copy_desired(
        &workspace,
        resource_id.clone(),
        "store/git/old",
        target.clone(),
        b"old\n",
    );
    let previous = commit_known_copy(&workspace, old);
    let desired = copy_desired(
        &workspace,
        resource_id.clone(),
        "store/git/new",
        target,
        b"new\n",
    );
    let desired_set = copy_desired_set(desired.clone());
    let mut locked = workspace.repository().acquire_exclusive().unwrap();
    begin_running_copy_action(
        &mut locked,
        &desired_set,
        PlannedFileCopyAction::Replace {
            desired,
            previous: previous.clone(),
        },
    );
    let temporary = locked
        .state()
        .active_operation()
        .unwrap()
        .actions()
        .next()
        .unwrap()
        .1
        .temporary_path()
        .unwrap()
        .clone();
    fs::write(&temporary, b"unmanaged temporary\n").unwrap();

    assert!(reconcile_active_operation(&mut locked, workspace.path("home").as_path()).unwrap());
    let (_, recorded) = locked
        .state()
        .active_operation()
        .unwrap()
        .actions()
        .next()
        .unwrap();
    assert_eq!(recorded.status(), ActionStatus::Uncertain);
    assert_eq!(fs::read(&temporary).unwrap(), b"unmanaged temporary\n");
    assert_eq!(
        locked.state().known().get_variant(&resource_id),
        Some(&KnownResource::FileCopy(previous))
    );

    let retained = TestWorkspace::new();
    let target = ResolvedPath::new(retained.path("home/.gitconfig")).unwrap();
    let old = copy_desired(
        &retained,
        resource_id.clone(),
        "store/git/old",
        target.clone(),
        b"old\n",
    );
    let previous = commit_known_copy(&retained, old);
    let desired = copy_desired(
        &retained,
        resource_id.clone(),
        "store/git/new",
        target,
        b"new\n",
    );
    let desired_set = copy_desired_set(desired.clone());
    let mut locked = retained.repository().acquire_exclusive().unwrap();
    begin_running_copy_action(
        &mut locked,
        &desired_set,
        PlannedFileCopyAction::Replace {
            desired: desired.clone(),
            previous: previous.clone(),
        },
    );
    let temporary = locked
        .state()
        .active_operation()
        .unwrap()
        .actions()
        .next()
        .unwrap()
        .1
        .temporary_path()
        .unwrap()
        .clone();
    fs::write(desired.target_path(), b"new\n").unwrap();
    fs::write(&temporary, b"new\n").unwrap();

    assert!(reconcile_active_operation(&mut locked, retained.path("home").as_path()).unwrap());
    let (_, recorded) = locked
        .state()
        .active_operation()
        .unwrap()
        .actions()
        .next()
        .unwrap();
    assert_eq!(recorded.status(), ActionStatus::Uncertain);
    assert_eq!(fs::read(&temporary).unwrap(), b"new\n");
    assert_eq!(
        locked.state().known().get_variant(&resource_id),
        Some(&KnownResource::FileCopy(previous))
    );
}

#[test]
fn recovery_keeps_a_partial_copy_relocation_uncertain_with_old_known() {
    let workspace = TestWorkspace::new();
    let resource_id = FullyQualifiedResourceId::parse("base/git-config").unwrap();
    let old_target = ResolvedPath::new(workspace.path("home/.gitconfig")).unwrap();
    let old = copy_desired(
        &workspace,
        resource_id.clone(),
        "store/git/old",
        old_target,
        b"old\n",
    );
    let previous = commit_known_copy(&workspace, old);
    fs::create_dir(workspace.path("home/.config")).unwrap();
    let desired = copy_desired(
        &workspace,
        resource_id.clone(),
        "store/git/new",
        ResolvedPath::new(workspace.path("home/.config/gitconfig")).unwrap(),
        b"new\n",
    );
    let desired_set = copy_desired_set(desired.clone());
    let mut locked = workspace.repository().acquire_exclusive().unwrap();
    begin_running_copy_action(
        &mut locked,
        &desired_set,
        PlannedFileCopyAction::Relocate {
            desired: desired.clone(),
            previous: previous.clone(),
        },
    );
    fs::write(desired.target_path(), b"new\n").unwrap();

    assert!(reconcile_active_operation(&mut locked, workspace.path("home").as_path()).unwrap());
    let (_, recorded) = locked
        .state()
        .active_operation()
        .unwrap()
        .actions()
        .next()
        .unwrap();
    assert_eq!(recorded.status(), ActionStatus::Uncertain);
    assert_eq!(
        locked.state().known().get_variant(&resource_id),
        Some(&KnownResource::FileCopy(previous))
    );
}

#[test]
fn recovery_commits_or_fails_copy_relocation_from_recorded_conditions() {
    let successful = TestWorkspace::new();
    let resource_id = FullyQualifiedResourceId::parse("base/git-config").unwrap();
    let old_target = ResolvedPath::new(successful.path("home/.gitconfig")).unwrap();
    let old = copy_desired(
        &successful,
        resource_id.clone(),
        "store/git/old",
        old_target,
        b"old\n",
    );
    let previous = commit_known_copy(&successful, old);
    fs::create_dir(successful.path("home/.config")).unwrap();
    let desired = copy_desired(
        &successful,
        resource_id.clone(),
        "store/git/new",
        ResolvedPath::new(successful.path("home/.config/gitconfig")).unwrap(),
        b"new\n",
    );
    let desired_set = copy_desired_set(desired.clone());
    let mut locked = successful.repository().acquire_exclusive().unwrap();
    begin_running_copy_action(
        &mut locked,
        &desired_set,
        PlannedFileCopyAction::Relocate {
            desired: desired.clone(),
            previous: previous.clone(),
        },
    );
    fs::remove_file(previous.target_path()).unwrap();
    fs::write(desired.target_path(), b"new\n").unwrap();

    assert!(!reconcile_active_operation(&mut locked, successful.path("home").as_path()).unwrap());
    assert!(locked.state().active_operation().is_none());
    assert_eq!(
        locked.state().known().get_variant(&resource_id),
        Some(&KnownResource::FileCopy(KnownFileCopy::from_resolved(
            &desired
        )))
    );

    let failed = TestWorkspace::new();
    let old_target = ResolvedPath::new(failed.path("home/.gitconfig")).unwrap();
    let old = copy_desired(
        &failed,
        resource_id.clone(),
        "store/git/old",
        old_target,
        b"old\n",
    );
    let previous = commit_known_copy(&failed, old);
    fs::create_dir(failed.path("home/.config")).unwrap();
    let desired = copy_desired(
        &failed,
        resource_id.clone(),
        "store/git/new",
        ResolvedPath::new(failed.path("home/.config/gitconfig")).unwrap(),
        b"new\n",
    );
    let desired_set = copy_desired_set(desired.clone());
    let mut locked = failed.repository().acquire_exclusive().unwrap();
    begin_running_copy_action(
        &mut locked,
        &desired_set,
        PlannedFileCopyAction::Relocate {
            desired,
            previous: previous.clone(),
        },
    );

    assert!(!reconcile_active_operation(&mut locked, failed.path("home").as_path()).unwrap());
    assert!(locked.state().active_operation().is_none());
    assert_eq!(
        locked.state().known().get_variant(&resource_id),
        Some(&KnownResource::FileCopy(previous))
    );
}

#[test]
fn recovery_removes_copy_known_only_for_the_recorded_missing_postcondition() {
    let successful = TestWorkspace::new();
    let resource_id = FullyQualifiedResourceId::parse("base/git-config").unwrap();
    let target = ResolvedPath::new(successful.path("home/.gitconfig")).unwrap();
    let old = copy_desired(
        &successful,
        resource_id.clone(),
        "store/git/old",
        target.clone(),
        b"old\n",
    );
    let previous = commit_known_copy(&successful, old.clone());
    let desired_set = copy_desired_set(old);
    let mut locked = successful.repository().acquire_exclusive().unwrap();
    begin_running_copy_action(
        &mut locked,
        &desired_set,
        PlannedFileCopyAction::Remove { previous },
    );
    fs::remove_file(target).unwrap();
    assert!(!reconcile_active_operation(&mut locked, successful.path("home").as_path()).unwrap());
    assert!(locked.state().known().get_variant(&resource_id).is_none());

    let retained = TestWorkspace::new();
    let target = ResolvedPath::new(retained.path("home/.gitconfig")).unwrap();
    let old = copy_desired(
        &retained,
        resource_id.clone(),
        "store/git/old",
        target,
        b"old\n",
    );
    let previous = commit_known_copy(&retained, old.clone());
    let desired_set = copy_desired_set(old);
    let mut locked = retained.repository().acquire_exclusive().unwrap();
    begin_running_copy_action(
        &mut locked,
        &desired_set,
        PlannedFileCopyAction::Remove {
            previous: previous.clone(),
        },
    );
    assert!(!reconcile_active_operation(&mut locked, retained.path("home").as_path()).unwrap());
    assert_eq!(
        locked.state().known().get_variant(&resource_id),
        Some(&KnownResource::FileCopy(previous))
    );
    assert!(locked.state().active_operation().is_none());
}

#[cfg(any(unix, windows))]
#[test]
fn recovery_classifies_link_to_copy_handoff_aftermath_from_recorded_effects() {
    let succeeded = TestWorkspace::new();
    let resource_id = FullyQualifiedResourceId::parse("base/git-config").unwrap();
    let old = commit_known_link(&succeeded);
    let target = ResolvedPath::new(succeeded.path("home/.gitconfig")).unwrap();
    let final_copy = copy_desired(
        &succeeded,
        resource_id.clone(),
        "store/git/final-copy",
        target.clone(),
        b"final copy\n",
    );
    let mut locked = succeeded.repository().acquire_exclusive().unwrap();
    begin_running_effect_handoff(
        &mut locked,
        old.clone(),
        ResolvedResource::FileCopy(final_copy.clone()),
    );
    fs::remove_file(&target).unwrap();
    fs::write(&target, b"final copy\n").unwrap();
    let action_id = locked
        .state()
        .active_operation()
        .unwrap()
        .actions()
        .next()
        .unwrap()
        .0
        .clone();
    locked.fail_next_commit_at(CommitStage::CreateTemporary);
    assert!(matches!(
        locked.commit_succeeded(&action_id),
        Err(StateRepositoryError::Commit(CommitError::Injected {
            stage: CommitStage::CreateTemporary
        }))
    ));
    assert!(!reconcile_active_operation(&mut locked, succeeded.path("home").as_path()).unwrap());
    assert_eq!(
        locked.state().known().get_variant(&resource_id),
        Some(&KnownResource::FileCopy(KnownFileCopy::from_resolved(
            &final_copy
        )))
    );

    let failed = TestWorkspace::new();
    let old = commit_known_link(&failed);
    let target = ResolvedPath::new(failed.path("home/.gitconfig")).unwrap();
    let final_copy = copy_desired(
        &failed,
        resource_id.clone(),
        "store/git/final-copy",
        target,
        b"final copy\n",
    );
    let mut locked = failed.repository().acquire_exclusive().unwrap();
    let temporary = begin_running_effect_handoff(
        &mut locked,
        old.clone(),
        ResolvedResource::FileCopy(final_copy),
    )
    .unwrap();
    fs::write(&temporary, b"final copy\n").unwrap();
    assert!(!reconcile_active_operation(&mut locked, failed.path("home").as_path()).unwrap());
    assert!(fs::symlink_metadata(temporary).is_err());
    assert_eq!(locked.state().known().get_variant(&resource_id), Some(&old));

    let uncertain = TestWorkspace::new();
    let old = commit_known_link(&uncertain);
    let target = ResolvedPath::new(uncertain.path("home/.gitconfig")).unwrap();
    let final_copy = copy_desired(
        &uncertain,
        resource_id.clone(),
        "store/git/final-copy",
        target,
        b"final copy\n",
    );
    let mut locked = uncertain.repository().acquire_exclusive().unwrap();
    let temporary = begin_running_effect_handoff(
        &mut locked,
        old.clone(),
        ResolvedResource::FileCopy(final_copy),
    )
    .unwrap();
    fs::write(&temporary, b"substituted temporary\n").unwrap();
    assert!(reconcile_active_operation(&mut locked, uncertain.path("home").as_path()).unwrap());
    let (_, action) = locked
        .state()
        .active_operation()
        .unwrap()
        .actions()
        .next()
        .unwrap();
    assert_eq!(action.status(), ActionStatus::Uncertain);
    assert_eq!(fs::read(temporary).unwrap(), b"substituted temporary\n");
    assert_eq!(locked.state().known().get_variant(&resource_id), Some(&old));
}

#[cfg(any(unix, windows))]
#[test]
fn recovery_classifies_copy_to_link_handoff_aftermath_from_recorded_effects() {
    let succeeded = TestWorkspace::new();
    let resource_id = FullyQualifiedResourceId::parse("base/git-config").unwrap();
    let target = ResolvedPath::new(succeeded.path("home/.gitconfig")).unwrap();
    let old_copy = copy_desired(
        &succeeded,
        resource_id.clone(),
        "store/git/old-copy",
        target.clone(),
        b"old copy\n",
    );
    let old = KnownResource::FileCopy(commit_known_copy(&succeeded, old_copy));
    succeeded.write("store/git/final-link", "final link\n");
    let final_link = ResolvedFileLink::new(
        resource_id.clone(),
        ResolvedPath::new(succeeded.path("store/git/final-link")).unwrap(),
        target.clone(),
    )
    .unwrap();
    let mut locked = succeeded.repository().acquire_exclusive().unwrap();
    begin_running_effect_handoff(
        &mut locked,
        old.clone(),
        ResolvedResource::FileLink(final_link.clone()),
    );
    fs::remove_file(&target).unwrap();
    create_test_file_link(final_link.source_path().as_path(), target.as_path());
    let action_id = locked
        .state()
        .active_operation()
        .unwrap()
        .actions()
        .next()
        .unwrap()
        .0
        .clone();
    locked.fail_next_commit_at(CommitStage::CreateTemporary);
    assert!(matches!(
        locked.commit_succeeded(&action_id),
        Err(StateRepositoryError::Commit(CommitError::Injected {
            stage: CommitStage::CreateTemporary
        }))
    ));
    assert!(!reconcile_active_operation(&mut locked, succeeded.path("home").as_path()).unwrap());
    assert_eq!(
        locked.state().known().get_variant(&resource_id),
        Some(&KnownResource::FileLink(
            crate::domain::known::KnownFileLink::from_resolved(&final_link)
        ))
    );

    let failed = TestWorkspace::new();
    let target = ResolvedPath::new(failed.path("home/.gitconfig")).unwrap();
    let old_copy = copy_desired(
        &failed,
        resource_id.clone(),
        "store/git/old-copy",
        target.clone(),
        b"old copy\n",
    );
    let old = KnownResource::FileCopy(commit_known_copy(&failed, old_copy));
    failed.write("store/git/final-link", "final link\n");
    let final_link = ResolvedFileLink::new(
        resource_id.clone(),
        ResolvedPath::new(failed.path("store/git/final-link")).unwrap(),
        target,
    )
    .unwrap();
    let mut locked = failed.repository().acquire_exclusive().unwrap();
    begin_running_effect_handoff(
        &mut locked,
        old.clone(),
        ResolvedResource::FileLink(final_link.clone()),
    );
    assert!(!reconcile_active_operation(&mut locked, failed.path("home").as_path()).unwrap());
    assert_eq!(locked.state().known().get_variant(&resource_id), Some(&old));

    let uncertain = TestWorkspace::new();
    let target = ResolvedPath::new(uncertain.path("home/.gitconfig")).unwrap();
    let old_copy = copy_desired(
        &uncertain,
        resource_id.clone(),
        "store/git/old-copy",
        target.clone(),
        b"old copy\n",
    );
    let old = KnownResource::FileCopy(commit_known_copy(&uncertain, old_copy));
    uncertain.write("store/git/final-link", "final link\n");
    let final_link = ResolvedFileLink::new(
        resource_id.clone(),
        ResolvedPath::new(uncertain.path("store/git/final-link")).unwrap(),
        target,
    )
    .unwrap();
    let mut locked = uncertain.repository().acquire_exclusive().unwrap();
    begin_running_effect_handoff(
        &mut locked,
        old.clone(),
        ResolvedResource::FileLink(final_link),
    );
    assert!(!reconcile_active_operation(&mut locked, uncertain.path("home").as_path()).unwrap());
    assert!(locked.state().active_operation().is_none());
    assert_eq!(locked.state().known().get_variant(&resource_id), Some(&old));
}
