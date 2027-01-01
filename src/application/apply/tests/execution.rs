use super::super::*;
use super::fixtures::TestWorkspace;
#[cfg(unix)]
use crate::domain::known::KnownDirectoryLink;
use crate::domain::known::KnownResource;
use crate::resolver::ResolverContext;
use crate::schema_generation::{CURRENT_MANAGED_GENERATION, current_profile};
#[cfg(unix)]
use crate::state::repository::{CommitError, CommitStage};
#[cfg(windows)]
use std::cell::RefCell;
use std::fs;
#[cfg(windows)]
use std::fs::File;
#[cfg(windows)]
use std::path::PathBuf;
#[cfg(windows)]
use std::process::Command;
#[cfg(windows)]
use std::rc::Rc;
#[cfg(windows)]
use std::sync::mpsc;

#[cfg(unix)]
#[test]
fn directory_replacement_post_observation_failure_retains_uncertain_operation_without_known_commit()
{
    use crate::test_support::{ExecutionBoundary, on_execution_boundary};
    use std::os::unix::fs::symlink;

    let workspace = TestWorkspace::new();
    fs::create_dir_all(workspace.path("store/old")).unwrap();
    fs::create_dir_all(workspace.path("store/new")).unwrap();
    fs::create_dir_all(workspace.path("store/other")).unwrap();
    fs::create_dir_all(workspace.path("home/.config")).unwrap();
    workspace.write(
        "config/environment.yaml",
        "schema_version: 2\ndefault_profile: base\nprofile_discovery:\n  paths: [../profiles]\nstores:\n  dotfiles:\n    type: local\n    properties:\n      path: ../store\n",
    );
    let profile = |source| {
        format!(
            "schema_version: {CURRENT_MANAGED_GENERATION}\nid: base\nresources:\n  nvim:\n    type: file\n    properties:\n      kind: directory\n      operation: link\n      source:\n        store: dotfiles\n        path: {source}\n      target: ~/.config/nvim\n"
        )
    };
    workspace.write("profiles/base.yaml", &profile("old"));
    let request = crate::application::queries::DeclarationRequest {
        context: ResolverContext::new(
            workspace.path("home"),
            workspace.path("config/loadout.yaml"),
            workspace.path("config/environment.yaml"),
            workspace.path("state"),
        )
        .unwrap(),
        root: None,
    };
    apply_request(&request, |_| true).unwrap();
    workspace.write("profiles/base.yaml", &profile("new"));
    let target = workspace.path("home/.config/nvim");
    let other = workspace.path("store/other");
    let _hook = on_execution_boundary(ExecutionBoundary::BeforePostObservation, move || {
        fs::remove_file(&target)?;
        symlink(other, target)
    });

    let failure = apply_request(&request, |_| true).unwrap_err();
    assert_eq!(failure.stage, ApplyStage::Execution);
    let state = workspace.repository().load().unwrap();
    let (_, action) = state.active_operation().unwrap().actions().next().unwrap();
    assert_eq!(action.kind(), ActionKind::ReplaceDirectoryLink);
    assert_eq!(action.status(), ActionStatus::Uncertain);
    assert_eq!(
        fs::read_link(workspace.path("home/.config/nvim")).unwrap(),
        workspace.path("store/other")
    );
    let expected_old = KnownDirectoryLink::new(
        FullyQualifiedResourceId::parse("base/nvim").unwrap(),
        ResolvedPath::new(workspace.path("store/old")).unwrap(),
        ResolvedPath::new(workspace.path("home/.config/nvim")).unwrap(),
        LinkTarget::new(ResolvedPath::new(workspace.path("store/old")).unwrap()),
    )
    .unwrap();
    assert_eq!(
        state.known().get_variant(expected_old.resource_id()),
        Some(&KnownResource::DirectoryLink(expected_old))
    );
}

#[cfg(windows)]
fn hold_link_without_delete_sharing(path: PathBuf) -> std::io::Result<File> {
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::FromRawHandle;
    use windows_sys::Win32::Foundation::{GENERIC_READ, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
        FILE_SHARE_WRITE, OPEN_EXISTING,
    };

    let mut name = path.as_os_str().encode_wide().collect::<Vec<_>>();
    name.push(0);
    // SAFETY: `name` is a NUL-terminated path buffer and all other arguments are valid for a synchronous handle open.
    let handle = unsafe {
        CreateFileW(
            name.as_ptr(),
            GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            std::ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: CreateFileW returned a newly owned file handle.
    Ok(unsafe { File::from_raw_handle(handle as _) })
}

#[cfg(unix)]
fn assert_relocation_recheck_failure_retains_old_known(workspace: &TestWorkspace) {
    let state = workspace.repository().load().unwrap();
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
    assert!(
        state
            .known()
            .get(&FullyQualifiedResourceId::parse("base/git-config").unwrap())
            .is_some()
    );
}

#[cfg(unix)]
fn assert_replacement_recheck_failure_retains_known(workspace: &TestWorkspace) {
    let state = workspace.repository().load().unwrap();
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
    assert!(
        state
            .known()
            .get(&FullyQualifiedResourceId::parse("base/git-config").unwrap())
            .is_some()
    );
}

#[cfg(unix)]
fn recorded_replacement_temporary(workspace: &TestWorkspace) -> ResolvedPath {
    workspace
        .repository()
        .load()
        .unwrap()
        .active_operation()
        .unwrap()
        .actions()
        .next()
        .unwrap()
        .1
        .replacement_facts()
        .unwrap()
        .temporary_path()
        .clone()
}

#[cfg(unix)]
#[test]
fn whole_plan_records_every_action_then_executes_in_plan_order_under_one_lock() {
    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "source\n");
    let resources = (0..12)
        .rev()
        .map(|n| (format!("r{n:02}"), format!("target{n:02}")))
        .collect::<Vec<_>>();
    let refs = resources
        .iter()
        .map(|(id, target)| (id.as_str(), target.as_str()))
        .collect::<Vec<_>>();
    let request = workspace.request(&refs);
    let mut observed = Vec::new();
    let report = apply_request_with_hooks(
        &request,
        |plan| {
            assert_eq!(plan.actions().len(), 12);
            assert!(
                workspace
                    .repository()
                    .load()
                    .unwrap()
                    .active_operation()
                    .is_none()
            );
            assert!(matches!(
                workspace.repository().acquire_exclusive(),
                Err(StateRepositoryError::LockContended { .. })
            ));
            true
        },
        |index, locked| {
            let persisted = workspace.repository().load().unwrap();
            let operation = persisted.active_operation().unwrap();
            assert_eq!(operation.actions().len(), 12);
            assert_eq!(persisted.known().resources().len(), index);
            let running = operation
                .actions()
                .find(|(_, action)| action.status() == ActionStatus::Running)
                .unwrap()
                .1;
            observed.push(running.resource_id().to_string());
            assert_eq!(locked.state(), &persisted);
        },
    )
    .unwrap();
    let ApplyReport::Applied { committed, .. } = report else {
        panic!("apply failed")
    };
    assert_eq!(
        observed,
        (0..12).map(|n| format!("base/r{n:02}")).collect::<Vec<_>>()
    );
    assert_eq!(
        committed
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>(),
        observed
    );
    let state = workspace.repository().load().unwrap();
    assert!(state.active_operation().is_none());
    for n in 0..12 {
        assert_eq!(
            fs::read_link(workspace.path(&format!("home/target{n:02}"))).unwrap(),
            workspace.path("store/git/config")
        );
    }
}

#[cfg(unix)]
#[test]
fn ordering_only_orchestration_edit_leaves_target_and_state_bytes_unchanged() {
    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "source\n");
    let request = workspace.request(&[]);
    workspace.write(
        "profiles/base.yaml",
        current_profile!("\nid: base\nstages:\n  first: { after: [] }\n  second: { after: [first] }\nresources:\n  first:\n    type: file\n    stage: first\n    properties:\n      kind: file\n      operation: link\n      source: { store: dotfiles, path: git/config }\n      target: ~/.first\n  second:\n    type: file\n    stage: second\n    depends_on: [first]\n    properties:\n      kind: file\n      operation: link\n      source: { store: dotfiles, path: git/config }\n      target: ~/.second\n"),
    );
    apply_request(&request, |_| true).unwrap();
    let before = workspace.target_and_state_snapshot();

    workspace.write(
        "profiles/base.yaml",
        current_profile!("\nid: base\nstages:\n  first: { after: [] }\n  second: { after: [] }\nresources:\n  first:\n    type: file\n    stage: first\n    properties:\n      kind: file\n      operation: link\n      source: { store: dotfiles, path: git/config }\n      target: ~/.first\n  second:\n    type: file\n    stage: second\n    properties:\n      kind: file\n      operation: link\n      source: { store: dotfiles, path: git/config }\n      target: ~/.second\n"),
    );
    let report = apply_request(&request, |_| true).unwrap();

    assert!(matches!(report, ApplyReport::Applied { committed, .. } if committed.is_empty()));
    assert_eq!(workspace.target_and_state_snapshot(), before);
}

#[cfg(unix)]
#[test]
fn stale_final_predecessor_removal_cleans_current_successor_reference() {
    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "source\n");
    let request = workspace.request(&[]);
    let profile = |include_early: bool| {
        let early = if include_early {
            "  early-item:\n    type: file\n    stage: early\n    properties:\n      kind: file\n      operation: link\n      source: { store: dotfiles, path: git/config }\n      target: ~/.early\n"
        } else {
            ""
        };
        format!(
            "schema_version: {CURRENT_MANAGED_GENERATION}\nid: base\nstages:\n  early: {{ after: [] }}\n  empty: {{ after: [early] }}\n  late: {{ after: [empty] }}\nresources:\n{early}  late-item:\n    type: file\n    stage: late\n    properties:\n      kind: file\n      operation: link\n      source: {{ store: dotfiles, path: git/config }}\n      target: ~/.late\n"
        )
    };
    workspace.write("profiles/base.yaml", &profile(true));
    apply_request(&request, |_| true).unwrap();
    let before = workspace.repository().load().unwrap();
    let late = before
        .known()
        .topology()
        .current_barriers()
        .iter()
        .find(|barrier| barrier.id == "stage/base/late")
        .unwrap();
    assert_eq!(late.after, ["stage/base/early"]);

    workspace.write("profiles/base.yaml", &profile(false));
    apply_request(&request, |_| true).unwrap();
    let after = workspace.repository().load().unwrap();
    assert!(after.active_operation().is_none());
    assert!(
        after
            .known()
            .get_variant(&FullyQualifiedResourceId::parse("base/early-item").unwrap())
            .is_none()
    );
    assert!(
        after
            .known()
            .topology()
            .current_barriers()
            .iter()
            .all(|barrier| barrier.id != "stage/base/early")
    );
    let late = after
        .known()
        .topology()
        .current_barriers()
        .iter()
        .find(|barrier| barrier.id == "stage/base/late")
        .unwrap();
    assert!(late.after.is_empty());
    assert!(workspace.path("home/.late").exists());
}

#[cfg(unix)]
#[test]
fn successful_output_action_advances_relation_for_an_existing_member() {
    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "original\n");
    workspace.write("store/git/alternate", "replacement\n");
    let request = workspace.request(&[]);
    let profile = |late_after: &str, late_source: &str| {
        format!(
            "schema_version: {CURRENT_MANAGED_GENERATION}\nid: base\nstages:\n  early: {{ after: [] }}\n  late: {{ after: [{late_after}] }}\nresources:\n  early-item:\n    type: file\n    stage: early\n    properties:\n      kind: file\n      operation: link\n      source: {{ store: dotfiles, path: git/config }}\n      target: ~/.early\n  late-item:\n    type: file\n    stage: late\n    properties:\n      kind: file\n      operation: link\n      source: {{ store: dotfiles, path: {late_source} }}\n      target: ~/.late\n"
        )
    };
    workspace.write("profiles/base.yaml", &profile("", "git/config"));
    apply_request(&request, |_| true).unwrap();
    let before = workspace.repository().load().unwrap();
    let late = before
        .known()
        .topology()
        .current_barriers()
        .iter()
        .find(|barrier| barrier.id == "stage/base/late")
        .unwrap();
    assert!(late.after.is_empty());
    assert_eq!(
        late.members,
        [FullyQualifiedResourceId::parse("base/late-item").unwrap()]
    );

    workspace.write("profiles/base.yaml", &profile("early", "git/alternate"));
    apply_request(&request, |_| true).unwrap();
    let after = workspace.repository().load().unwrap();
    let late = after
        .known()
        .topology()
        .current_barriers()
        .iter()
        .find(|barrier| barrier.id == "stage/base/late")
        .unwrap();
    assert_eq!(
        late.members,
        [FullyQualifiedResourceId::parse("base/late-item").unwrap()]
    );
    assert_eq!(late.after, ["stage/base/early"]);
}

#[cfg(unix)]
#[test]
fn current_advance_then_stale_shrink_uses_exact_projected_barrier() {
    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "source\n");
    let request = workspace.request(&[]);
    let profile = |include_new: bool, include_old: bool| {
        let resource = |id: &str, target: &str| {
            format!(
                "  {id}:\n    type: file\n    stage: shared\n    properties:\n      kind: file\n      operation: link\n      source: {{ store: dotfiles, path: git/config }}\n      target: {target}\n"
            )
        };
        format!(
            "schema_version: {CURRENT_MANAGED_GENERATION}\nid: base\nstages:\n  shared: {{ after: [] }}\nresources:\n{}{}",
            if include_new {
                resource("a-new", "~/.new")
            } else {
                String::new()
            },
            if include_old {
                resource("z-old", "~/.old")
            } else {
                String::new()
            }
        )
    };
    workspace.write("profiles/base.yaml", &profile(false, true));
    apply_request(&request, |_| true).unwrap();
    workspace.write("profiles/base.yaml", &profile(true, false));
    let report = apply_request(&request, |_| true).unwrap();
    assert!(matches!(report, ApplyReport::Applied { committed, .. } if committed.len() == 2));
    let state = workspace.repository().load().unwrap();
    assert!(state.active_operation().is_none());
    assert!(
        state
            .known()
            .get_variant(&FullyQualifiedResourceId::parse("base/z-old").unwrap())
            .is_none()
    );
    let barrier = state
        .known()
        .topology()
        .current_barriers()
        .iter()
        .find(|barrier| barrier.id == "stage/base/shared")
        .unwrap();
    assert_eq!(
        barrier.members,
        [FullyQualifiedResourceId::parse("base/a-new").unwrap()]
    );
}

#[cfg(unix)]
#[test]
fn partial_success_through_empty_phase_publishes_only_verified_membership() {
    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "source\n");
    let request = workspace.request(&[]);
    workspace.write(
        "profiles/base.yaml",
        current_profile!("\nid: base\nstages:\n  early: { after: [] }\n  empty: { after: [early] }\n  late: { after: [empty] }\nresources:\n  early-item:\n    type: file\n    stage: early\n    properties:\n      kind: file\n      operation: link\n      source: { store: dotfiles, path: git/config }\n      target: ~/.early\n  late-item:\n    type: file\n    stage: late\n    properties:\n      kind: file\n      operation: link\n      source: { store: dotfiles, path: git/config }\n      target: ~/.late\n"),
    );
    let failure = apply_request_with_hooks(
        &request,
        |_| true,
        |index, locked| {
            if index == 1 {
                locked.fail_next_commit_at(CommitStage::ReplaceState);
            }
        },
    )
    .unwrap_err();
    assert_eq!(failure.stage, ApplyStage::Execution);
    assert_eq!(
        failure.committed,
        [FullyQualifiedResourceId::parse("base/early-item").unwrap()]
    );
    let state = workspace.repository().load().unwrap();
    assert!(
        state
            .known()
            .get_variant(&FullyQualifiedResourceId::parse("base/late-item").unwrap())
            .is_none()
    );
    assert_eq!(state.known().topology().current_barriers().len(), 1);
    assert_eq!(
        state.known().topology().current_barriers()[0].id,
        "stage/base/early"
    );
}

#[cfg(unix)]
#[test]
fn inherited_recorded_order_schedules_current_predecessor_before_new_member() {
    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "original\n");
    workspace.write("store/git/alternate", "replacement\n");
    let request = workspace.request(&[]);
    let profile = |late_after: &str, early_source: &str, new_member: bool| {
        let new_member = if new_member {
            "  a-new:\n    type: file\n    stage: late\n    properties:\n      kind: file\n      operation: link\n      source: { store: dotfiles, path: git/config }\n      target: ~/.new\n"
        } else {
            ""
        };
        format!(
            "schema_version: {CURRENT_MANAGED_GENERATION}\nid: base\nstages:\n  early: {{ after: [] }}\n  late: {{ after: [{late_after}] }}\nresources:\n{new_member}  z-early:\n    type: file\n    stage: early\n    properties:\n      kind: file\n      operation: link\n      source: {{ store: dotfiles, path: {early_source} }}\n      target: ~/.early\n  z-late:\n    type: file\n    stage: late\n    properties:\n      kind: file\n      operation: link\n      source: {{ store: dotfiles, path: git/config }}\n      target: ~/.late\n"
        )
    };
    workspace.write("profiles/base.yaml", &profile("early", "git/config", false));
    apply_request(&request, |_| true).unwrap();
    workspace.write("profiles/base.yaml", &profile("", "git/alternate", true));
    let report = apply_request(&request, |_| true).unwrap();
    let ApplyReport::Applied { committed, .. } = report else {
        panic!("recorded predecessor should be scheduled before the new member");
    };
    assert_eq!(
        committed,
        [
            FullyQualifiedResourceId::parse("base/z-early").unwrap(),
            FullyQualifiedResourceId::parse("base/a-new").unwrap()
        ]
    );
    let state = workspace.repository().load().unwrap();
    let late = state
        .known()
        .topology()
        .current_barriers()
        .iter()
        .find(|barrier| barrier.id == "stage/base/late")
        .unwrap();
    assert_eq!(late.after, ["stage/base/early"]);
    assert_eq!(
        late.members,
        [
            FullyQualifiedResourceId::parse("base/a-new").unwrap(),
            FullyQualifiedResourceId::parse("base/z-late").unwrap()
        ]
    );

    let failed_workspace = TestWorkspace::new();
    failed_workspace.write("store/git/config", "original\n");
    failed_workspace.write("store/git/alternate", "replacement\n");
    let failed_request = failed_workspace.request(&[]);
    failed_workspace.write("profiles/base.yaml", &profile("early", "git/config", false));
    apply_request(&failed_request, |_| true).unwrap();
    failed_workspace.write("profiles/base.yaml", &profile("", "git/alternate", true));
    let failure = apply_request_with_hooks(
        &failed_request,
        |_| true,
        |index, _| {
            if index == 0 {
                fs::remove_file(failed_workspace.path("home/.early")).unwrap();
                failed_workspace.write("home/.early", "unmanaged");
            }
        },
    )
    .unwrap_err();
    assert_eq!(failure.stage, ApplyStage::Execution);
    let failed_state = failed_workspace.repository().load().unwrap();
    let operation = failed_state.active_operation().unwrap();
    let (new_action_id, new_action) = operation
        .actions()
        .find(|(_, action)| action.resource_id().as_str() == "base/a-new")
        .unwrap();
    assert_eq!(new_action.status(), ActionStatus::Skipped);
    assert!(matches!(
        operation.skip_reason(new_action_id),
        Some(crate::state::operation::SkipReason::Dependency { .. })
    ));
    assert!(
        failed_state
            .known()
            .get_variant(&FullyQualifiedResourceId::parse("base/a-new").unwrap())
            .is_none()
    );
    assert!(!failed_workspace.path("home/.new").exists());
}

#[cfg(unix)]
#[test]
fn recorded_graph_schedule_and_topology_delta_commit_are_executor_atomic() {
    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "source\n");
    let request = workspace.request(&[]);
    workspace.write(
        "profiles/base.yaml",
        current_profile!("\nid: base\nstages:\n  first: { after: [] }\n  second: { after: [first] }\nresources:\n  first:\n    type: file\n    stage: first\n    properties:\n      kind: file\n      operation: link\n      source: { store: dotfiles, path: git/config }\n      target: ~/.first\n  second:\n    type: file\n    stage: second\n    depends_on: [first]\n    properties:\n      kind: file\n      operation: link\n      source: { store: dotfiles, path: git/config }\n      target: ~/.second\n"),
    );
    let mut observed = Vec::new();
    let failure = apply_request_with_hooks(
        &request,
        |_| true,
        |index, locked| {
            let operation = locked.state().active_operation().unwrap();
            let running = operation
                .actions()
                .find(|(_, action)| action.status() == ActionStatus::Running)
                .unwrap();
            observed.push(running.1.resource_id().to_string());
            if index == 1 {
                locked.fail_next_commit_at(CommitStage::ReplaceState);
            }
        },
    )
    .unwrap_err();

    assert_eq!(observed, ["base/first", "base/second"]);
    assert_eq!(failure.stage, ApplyStage::Execution);
    let state = workspace.repository().load().unwrap();
    let operation = state.active_operation().unwrap();
    assert_eq!(
        operation
            .schedule()
            .iter()
            .map(|id| operation.action(id).unwrap().resource_id().as_str())
            .collect::<Vec<_>>(),
        observed
    );
    assert_eq!(state.known().resources().count(), 1);
    assert_eq!(state.known().topology().current_direct().len(), 0);
    assert!(
        state
            .known()
            .topology()
            .current_barriers()
            .iter()
            .all(|barrier| barrier.id != "stage/base/second")
    );
}

#[cfg(unix)]
#[test]
fn unstaged_action_is_not_published_as_a_barrier_member() {
    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "source\n");
    let request = workspace.request(&[]);
    workspace.write(
        "profiles/base.yaml",
        current_profile!("\nid: base\nstages:\n  staged: { after: [] }\nresources:\n  staged:\n    type: file\n    stage: staged\n    properties:\n      kind: file\n      operation: link\n      source: { store: dotfiles, path: git/config }\n      target: ~/.staged\n  unstaged:\n    type: file\n    properties:\n      kind: file\n      operation: link\n      source: { store: dotfiles, path: git/config }\n      target: ~/.unstaged\n"),
    );
    apply_request(&request, |_| true).unwrap();

    let state = workspace.repository().load().unwrap();
    assert_eq!(state.known().topology().current_barriers().len(), 1);
    assert_eq!(
        state.known().topology().current_barriers()[0].members,
        [FullyQualifiedResourceId::parse("base/staged").unwrap()]
    );
}

#[cfg(unix)]
#[test]
fn satisfied_predecessor_runs_only_its_successor_without_a_synthetic_action() {
    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "source\n");
    let request = workspace.request(&[]);
    workspace.write(
        "profiles/base.yaml",
        current_profile!("\nid: base\nresources:\n  predecessor:\n    type: file\n    properties:\n      kind: file\n      operation: link\n      source: { store: dotfiles, path: git/config }\n      target: ~/.predecessor\n"),
    );
    apply_request(&request, |_| true).unwrap();
    workspace.write(
        "profiles/base.yaml",
        current_profile!("\nid: base\nresources:\n  predecessor:\n    type: file\n    properties:\n      kind: file\n      operation: link\n      source: { store: dotfiles, path: git/config }\n      target: ~/.predecessor\n  successor:\n    type: file\n    depends_on: [predecessor]\n    properties:\n      kind: file\n      operation: link\n      source: { store: dotfiles, path: git/config }\n      target: ~/.successor\n"),
    );
    let mut action_count = None;
    let report = apply_request_with_hooks(
        &request,
        |_| true,
        |_, locked| {
            let operation = locked.state().active_operation().unwrap();
            action_count = Some(operation.actions().count());
            assert_eq!(operation.schedule().len(), 1);
        },
    )
    .unwrap();

    assert!(
        matches!(report, ApplyReport::Applied { committed, .. } if committed == [FullyQualifiedResourceId::parse("base/successor").unwrap()])
    );
    assert_eq!(action_count, Some(1));
    assert!(
        workspace
            .repository()
            .load()
            .unwrap()
            .active_operation()
            .is_none()
    );
}

#[cfg(unix)]
#[test]
fn later_recheck_failure_retains_earlier_success_and_skips_every_remaining_action() {
    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "source\n");
    let request = workspace.request(&[("c", "c"), ("b", "b"), ("a", "a")]);
    let failure = apply_request_with_hooks(
        &request,
        |_| true,
        |index, _| {
            if index == 1 {
                workspace.write("home/b", "unmanaged");
            }
        },
    )
    .unwrap_err();
    assert_eq!(failure.stage, ApplyStage::Execution);
    assert_eq!(
        failure
            .committed
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>(),
        ["base/a"]
    );
    assert_eq!(
        fs::read_to_string(workspace.path("home/b")).unwrap(),
        "unmanaged"
    );
    assert!(!workspace.path("home/c").exists());
    let state = workspace.repository().load().unwrap();
    assert_eq!(state.known().resources().len(), 1);
    assert_eq!(
        failure.operation,
        Some(OperationOutcome::Retained(
            state.active_operation().unwrap().clone()
        ))
    );
    assert!(failure.commit_failure.is_none());
    assert_eq!(
        failure
            .affected_action
            .as_ref()
            .unwrap()
            .resource_id
            .as_str(),
        "base/b"
    );
    let statuses = state
        .active_operation()
        .unwrap()
        .actions()
        .map(|(_, a)| (a.resource_id().to_string(), a.status()))
        .collect::<Vec<_>>();
    assert_eq!(
        statuses,
        [
            ("base/a".into(), ActionStatus::Succeeded),
            ("base/b".into(), ActionStatus::Uncertain),
            ("base/c".into(), ActionStatus::Skipped)
        ]
    );
    // Initial recovery uncertainty is a different stage and prevents even reading current YAML.
    workspace.write("config/environment.yaml", "invalid");
    let next = apply_request(&request, |_| {
        panic!("no confirmation after uncertain recovery")
    })
    .unwrap_err();
    assert_eq!(next.stage, ApplyStage::Recovery);
    assert_eq!(next.operation, failure.operation);
    assert_eq!(next.affected_action, failure.affected_action);
    assert!(matches!(
        next.cause,
        ApplyFailureCause::Lifecycle(ApplyError::RecoveryRequired)
    ));
}

#[cfg(unix)]
#[test]
fn skipped_progress_commit_failure_identifies_the_unwritten_action() {
    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "source\n");
    let request = workspace.request(&[("a", "a"), ("b", "b"), ("c", "c")]);
    let failure = apply_request_with_hooks(
        &request,
        |_| true,
        |index, locked| {
            if index == 1 {
                workspace.write("home/b", "unmanaged");
                locked.fail_commit_after(1, CommitStage::ReplaceState);
            }
        },
    )
    .unwrap_err();
    assert_eq!(failure.stage, ApplyStage::Execution);
    assert_eq!(
        failure
            .affected_action
            .as_ref()
            .unwrap()
            .resource_id
            .as_str(),
        "base/c"
    );
    assert_eq!(
        failure.commit_failure,
        Some(CommitFailureEffect::PreviousStateRetained)
    );
    let Some(OperationOutcome::Retained(operation)) = failure.operation else {
        panic!("operation must be retained")
    };
    assert_eq!(
        operation
            .actions()
            .map(|(_, action)| action.status())
            .collect::<Vec<_>>(),
        [
            ActionStatus::Succeeded,
            ActionStatus::Uncertain,
            ActionStatus::Pending
        ]
    );
    assert_eq!(
        workspace.repository().load().unwrap().active_operation(),
        Some(&operation)
    );
}

#[cfg(unix)]
#[test]
fn closure_commit_failure_reports_retained_or_closed_record_with_durability() {
    for fault in [CommitStage::ReplaceState, CommitStage::FlushDirectory] {
        let workspace = TestWorkspace::new();
        workspace.write("store/git/config", "source\n");
        let request = workspace.request(&[("a", "a")]);
        let failure = apply_request_with_hooks(
            &request,
            |_| true,
            |_, locked| {
                locked.fail_commit_after(1, fault);
            },
        )
        .unwrap_err();
        assert_eq!(failure.stage, ApplyStage::Closure);
        assert!(failure.affected_action.is_none());
        assert_eq!(failure.committed.len(), 1);
        let state = workspace.repository().load().unwrap();
        let operation = match failure.operation.as_ref().unwrap() {
            OperationOutcome::Retained(operation) => {
                assert_eq!(fault, CommitStage::ReplaceState);
                assert_eq!(state.active_operation(), Some(operation));
                assert_eq!(
                    failure.commit_failure,
                    Some(CommitFailureEffect::PreviousStateRetained)
                );
                operation
            }
            OperationOutcome::Closed(operation) => {
                assert_eq!(fault, CommitStage::FlushDirectory);
                assert!(state.active_operation().is_none());
                assert_eq!(
                    failure.commit_failure,
                    Some(CommitFailureEffect::ReplacedDurabilityUnconfirmed)
                );
                operation
            }
            OperationOutcome::Absent => panic!("the operation began"),
        };
        assert_eq!(
            operation.actions().next().unwrap().1.status(),
            ActionStatus::Succeeded
        );
        let saved = failure.operation.clone();
        // A later invocation may change the repository after the lock is released.
        apply_request(&request, |_| true).unwrap();
        assert_eq!(failure.operation, saved);
    }
}

#[cfg(unix)]
#[test]
fn empty_noop_and_mixed_plans_confirm_but_record_only_required_transitions() {
    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "source\n");
    let empty = workspace.request(&[]);
    let report = apply_request(&empty, |plan| {
        assert!(plan.actions().is_empty());
        true
    })
    .unwrap();
    assert!(matches!(report, ApplyReport::Applied { committed, .. } if committed.is_empty()));
    assert!(!workspace.path("state/state.json").exists());
    let request = workspace.request(&[("a", "a")]);
    apply_request(&request, |_| true).unwrap();
    let before = fs::read(workspace.path("state/state.json")).unwrap();
    assert!(matches!(
        apply_request(&request, |_| false).unwrap(),
        ApplyReport::Declined { .. }
    ));
    let report = apply_request(&request, |plan| {
        assert_eq!(plan.actions()[0].kind(), ActionKind::Noop);
        true
    })
    .unwrap();
    assert!(matches!(report, ApplyReport::Applied { committed, .. } if committed.is_empty()));
    assert_eq!(
        fs::read(workspace.path("state/state.json")).unwrap(),
        before
    );
    let request = workspace.request(&[("a", "a"), ("b", "b")]);
    apply_request_with_hooks(
        &request,
        |_| true,
        |_, locked| {
            let op = locked.state().active_operation().unwrap();
            assert_eq!(op.actions().len(), 1);
            assert_eq!(
                op.actions().next().unwrap().1.resource_id().as_str(),
                "base/b"
            );
        },
    )
    .unwrap();
}

#[cfg(unix)]
#[test]
fn enabled_removal_and_creation_commit_in_deterministic_phases() {
    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "source\n");
    let initial = workspace.request(&[("stale", "stale")]);
    apply_request(&initial, |_| true).unwrap();
    let request = workspace.request(&[("new", "new")]);
    let report = apply_request(&request, |plan| {
        assert_eq!(plan.actions()[0].kind(), ActionKind::CreateLink);
        assert_eq!(plan.actions()[1].kind(), ActionKind::RemoveLink);
        true
    })
    .unwrap();
    assert!(matches!(report, ApplyReport::Applied { committed, .. } if committed.len() == 2));
    assert_eq!(
        fs::read_link(workspace.path("home/new")).unwrap(),
        workspace.path("store/git/config")
    );
    assert!(!workspace.path("home/stale").exists());
}

#[cfg(unix)]
#[test]
fn phase_two_handoff_then_phase_three_forget_are_state_only_and_sequential() {
    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "source\n");
    let initial = workspace.request(&[("old", "shared"), ("stale", "stale")]);
    apply_request(&initial, |_| true).unwrap();
    fs::remove_file(workspace.path("home/stale")).unwrap();
    let request = workspace.request(&[("new", "shared"), ("z", "z")]);
    let mut sequence = Vec::new();
    apply_request_with_hooks(
        &request,
        |_| true,
        |_, locked| {
            let op = locked.state().active_operation().unwrap();
            assert!(op.actions().all(|(_, a)| a.replacement_facts().is_none()));
            let running = op
                .actions()
                .find(|(_, a)| a.status() == ActionStatus::Running)
                .unwrap()
                .1;
            sequence.push(running.kind());
        },
    )
    .unwrap();
    assert_eq!(
        sequence,
        [
            ActionKind::ReplaceOwnership,
            ActionKind::ForgetMissing,
            ActionKind::CreateLink,
        ]
    );
    let state = workspace.repository().load().unwrap();
    assert_eq!(
        state
            .known()
            .resources()
            .map(|r| r.resource_id().as_str())
            .collect::<Vec<_>>(),
        ["base/new", "base/z"]
    );
    assert_eq!(
        fs::read_link(workspace.path("home/shared")).unwrap(),
        workspace.path("store/git/config")
    );
}

#[cfg(unix)]
#[test]
fn failure_in_forget_phase_stops_later_forgets_and_closes_definite_failure() {
    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "source\n");
    let initial = workspace.request(&[("old", "shared"), ("stale-a", "a"), ("stale-b", "b")]);
    apply_request(&initial, |_| true).unwrap();
    fs::remove_file(workspace.path("home/a")).unwrap();
    fs::remove_file(workspace.path("home/b")).unwrap();
    let request = workspace.request(&[("new", "shared"), ("z", "z")]);
    let mut started = Vec::new();
    let failure = apply_request_with_hooks(
        &request,
        |_| true,
        |index, locked| {
            started.push(index);
            if index == 1 {
                workspace.write("home/a", "unmanaged");
            }
            assert!(locked.state().active_operation().is_some());
        },
    )
    .unwrap_err();
    assert_eq!(failure.stage, ApplyStage::Execution);
    assert_eq!(
        failure
            .affected_action
            .as_ref()
            .unwrap()
            .resource_id
            .as_str(),
        "base/stale-a"
    );
    assert!(failure.commit_failure.is_none());
    let Some(OperationOutcome::Closed(operation)) = &failure.operation else {
        panic!("definite failure must report the closed record")
    };
    assert_eq!(
        operation
            .actions()
            .map(|(_, action)| action.status())
            .collect::<Vec<_>>(),
        [
            ActionStatus::Succeeded,
            ActionStatus::Failed,
            ActionStatus::Skipped,
            ActionStatus::Skipped
        ]
    );
    assert_eq!(started, [0, 1]);
    assert_eq!(
        failure
            .committed
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>(),
        ["base/new"]
    );
    let state = workspace.repository().load().unwrap();
    assert!(state.active_operation().is_none());
    assert_eq!(
        state
            .known()
            .resources()
            .map(|r| r.resource_id().as_str())
            .collect::<Vec<_>>(),
        ["base/new", "base/stale-a", "base/stale-b"]
    );
    assert_eq!(
        fs::read_to_string(workspace.path("home/a")).unwrap(),
        "unmanaged"
    );
    assert!(!workspace.path("home/b").exists());
}

#[cfg(unix)]
#[test]
fn sequential_executor_boundary_keeps_relocation_contiguous() {
    use std::os::unix::fs::symlink;
    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "source\n");
    let initial = workspace.request(&[("move", "old"), ("stale", "stale")]);
    apply_request(&initial, |_| true).unwrap();
    fs::remove_file(workspace.path("home/stale")).unwrap();
    let request = workspace.request(&[("move", "new")]);
    let resolved = crate::application::queries::resolve_request(&request).unwrap();
    let mut locked = workspace.repository().acquire_exclusive().unwrap();
    let inspector = FileLinkInspector::new(workspace.path("home").as_path()).unwrap();
    let actual = inspector
        .inspect(resolved.desired(), locked.state().known())
        .unwrap();
    let plan = plan(resolved.desired(), locked.state().known(), &actual);
    assert_eq!(
        plan.resource_actions()
            .iter()
            .map(PlannedResourceAction::kind)
            .collect::<Vec<_>>(),
        [ActionKind::RelocateLink, ActionKind::ForgetMissing]
    );
    let ids = locked
        .begin_resource_actions(
            desired_hash(resolved.desired()).unwrap(),
            plan.resource_actions(),
        )
        .unwrap();
    let mut committed = Vec::new();
    // Controlled executor substitute proves coordinator sequencing; it makes
    // no claim about a supported expected-entry deletion platform primitive.
    execute_resource_actions(
        &mut locked,
        workspace.path("home").as_path(),
        plan.resource_actions(),
        &ids,
        &mut committed,
        &mut None,
        |_, _| {},
        |action, recorded, _, _| {
            match action.kind() {
                ActionKind::RelocateLink => {
                    let facts = recorded.relocation_facts().unwrap();
                    symlink(
                        facts.new_link_target().as_path().as_ref(),
                        facts.new_target_path().as_ref(),
                    )
                    .unwrap();
                    assert!(condition_holds(&inspector, &action.postconditions()[1]).unwrap());
                    let state = workspace.repository().load().unwrap();
                    assert_eq!(
                        state
                            .active_operation()
                            .unwrap()
                            .action(&ids[1])
                            .unwrap()
                            .status(),
                        ActionStatus::Pending
                    );
                    assert_eq!(state.known().resources().len(), 2);
                    fs::remove_file(facts.old_target_path().as_ref()).unwrap();
                    assert!(
                        action
                            .postconditions()
                            .iter()
                            .all(|condition| condition_holds(&inspector, condition).unwrap())
                    );
                }
                ActionKind::ForgetMissing => {
                    assert!(!workspace.path("home/old").exists());
                    assert_eq!(
                        fs::read_link(workspace.path("home/new")).unwrap(),
                        workspace.path("store/git/config")
                    );
                    assert_eq!(
                        workspace
                            .repository()
                            .load()
                            .unwrap()
                            .active_operation()
                            .unwrap()
                            .action(&ids[0])
                            .unwrap()
                            .status(),
                        ActionStatus::Succeeded
                    );
                    FileLinkExecutor::new(workspace.path("home").as_path())
                        .unwrap()
                        .execute_forget_missing(match action {
                            PlannedResourceAction::FileLink(action) => action,
                            _ => panic!("unexpected non-link action"),
                        })
                        .unwrap();
                }
                _ => panic!("unexpected action"),
            }
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(committed.len(), 2);
    locked.close_finished_operation().unwrap();
}

#[cfg(unix)]
#[test]
fn enabled_replacement_actions_allow_an_earlier_create() {
    for kind in [ActionKind::ReplaceLink, ActionKind::ReplaceOwnership] {
        let workspace = TestWorkspace::new();
        workspace.write("store/git/config", "old\n");
        workspace.write("store/git/replacement", "new\n");
        let initial = workspace.request(&[("old", "old")]);
        apply_request(&initial, |_| true).unwrap();
        let request = match kind {
            ActionKind::ReplaceLink => workspace.request(&[("old", "old"), ("create", "create")]),
            ActionKind::ReplaceOwnership => {
                workspace.request(&[("renamed", "old"), ("create", "create")])
            }
            _ => unreachable!(),
        };
        let yaml = fs::read_to_string(workspace.path("profiles/base.yaml"))
            .unwrap()
            .replace("path: git/config", "path: git/replacement");
        workspace.write("profiles/base.yaml", &yaml);
        let report = apply_request(&request, |plan| {
            assert!(plan.actions().iter().any(|action| action.kind() == kind));
            true
        })
        .unwrap();
        assert!(matches!(report, ApplyReport::Applied { .. }));
    }
}

#[cfg(unix)]
#[test]
fn stale_success_with_a_failed_commit_retains_running_and_prior_known() {
    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "source contents\n");
    workspace
        .coordinator()
        .apply_create_link(&workspace.input(), |_| true)
        .unwrap();
    fs::remove_file(workspace.path("home/.gitconfig")).unwrap();
    let repository = workspace.repository();
    let before = repository.load().unwrap();

    let error = workspace
        .coordinator()
        .apply_stale_link_with_after_running(&workspace.stale_input(), |locked| {
            let durable = repository.load().unwrap();
            assert_eq!(durable.known(), before.known());
            let (_, action) = durable
                .active_operation()
                .unwrap()
                .actions()
                .next()
                .unwrap();
            assert_eq!(action.status(), ActionStatus::Running);
            locked.fail_next_commit_at(CommitStage::CreateTemporary);
        })
        .unwrap_err();
    assert!(matches!(
        error,
        ApplyError::State(StateRepositoryError::Commit(CommitError::Injected {
            stage: CommitStage::CreateTemporary
        }))
    ));
    let after = repository.load().unwrap();
    assert_eq!(after.known(), before.known());
    let (_, action) = after.active_operation().unwrap().actions().next().unwrap();
    assert_eq!(action.status(), ActionStatus::Running);
    assert!(!workspace.path("home/.gitconfig").exists());
    assert_eq!(
        fs::read_to_string(workspace.path("store/git/config")).unwrap(),
        "source contents\n"
    );
}

#[cfg(unix)]
#[test]
fn replace_link_replaces_the_managed_link_and_commits_known() {
    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "old source\n");
    workspace.write("store/git/replacement", "new source\n");
    workspace
        .coordinator()
        .apply_create_link(&workspace.input(), |_| true)
        .unwrap();
    let replacement = workspace.replacement_input();
    let result = workspace
        .coordinator()
        .apply_replace_link(&replacement, |_| true)
        .unwrap();
    assert!(matches!(result, ReplaceLinkApplyResult::Applied { .. }));
    assert_eq!(
        fs::read_link(workspace.path("home/.gitconfig")).unwrap(),
        workspace.path("store/git/replacement")
    );
    let state = workspace.repository().load().unwrap();
    assert!(state.active_operation().is_none());
    let known = state
        .known()
        .get(&FullyQualifiedResourceId::parse("base/git-config").unwrap())
        .unwrap();
    assert_eq!(
        known.link_target().as_path().as_ref(),
        workspace.path("store/git/replacement")
    );
}

#[cfg(unix)]
#[test]
fn replacement_rejects_a_source_change_before_the_final_rename_recheck() {
    use crate::test_support::{ExecutionBoundary, on_execution_boundary};
    use std::os::unix::fs::symlink;

    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "old source\n");
    workspace.write("store/git/replacement", "new source\n");
    workspace.write("store/git/other", "substituted source\n");
    workspace
        .coordinator()
        .apply_create_link(&workspace.input(), |_| true)
        .unwrap();
    let source = workspace.path("store/git/replacement");
    let other = workspace.path("store/git/other");
    let _hook = on_execution_boundary(
        ExecutionBoundary::BeforeReplacementRenameRecheck,
        move || {
            fs::remove_file(&source)?;
            symlink(other, source)
        },
    );

    let result = workspace
        .coordinator()
        .apply_replace_link(&workspace.replacement_input(), |_| true)
        .unwrap();

    assert!(matches!(result, ReplaceLinkApplyResult::Uncertain { .. }));
    assert_eq!(
        fs::read_link(workspace.path("home/.gitconfig")).unwrap(),
        workspace.path("store/git/config")
    );
    assert_eq!(
        fs::read_link(recorded_replacement_temporary(&workspace).as_path()).unwrap(),
        workspace.path("store/git/replacement")
    );
    let state = workspace.repository().load().unwrap();
    assert!(
        state
            .known()
            .get(&FullyQualifiedResourceId::parse("base/git-config").unwrap())
            .is_some()
    );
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
}

#[cfg(unix)]
#[test]
fn replacement_rejects_a_target_change_before_the_final_rename_recheck() {
    use crate::test_support::{ExecutionBoundary, on_execution_boundary};
    use std::os::unix::fs::symlink;

    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "old source\n");
    workspace.write("store/git/replacement", "new source\n");
    workspace.write("store/git/other", "substituted target\n");
    workspace
        .coordinator()
        .apply_create_link(&workspace.input(), |_| true)
        .unwrap();
    let target = workspace.path("home/.gitconfig");
    let other = workspace.path("store/git/other");
    let _hook = on_execution_boundary(
        ExecutionBoundary::BeforeReplacementRenameRecheck,
        move || {
            fs::remove_file(&target)?;
            symlink(other, target)
        },
    );

    let result = workspace
        .coordinator()
        .apply_replace_link(&workspace.replacement_input(), |_| true)
        .unwrap();

    assert!(matches!(result, ReplaceLinkApplyResult::Uncertain { .. }));
    assert_eq!(
        fs::read_link(workspace.path("home/.gitconfig")).unwrap(),
        workspace.path("store/git/other")
    );
    assert_replacement_recheck_failure_retains_known(&workspace);
    assert_eq!(
        fs::read_link(recorded_replacement_temporary(&workspace).as_path()).unwrap(),
        workspace.path("store/git/replacement")
    );
}

#[cfg(unix)]
#[test]
fn replacement_rejects_a_recorded_temporary_change_before_the_final_rename_recheck() {
    use crate::test_support::{ExecutionBoundary, on_execution_boundary};
    use std::os::unix::fs::symlink;

    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "old source\n");
    workspace.write("store/git/replacement", "new source\n");
    workspace.write("store/git/other", "substituted temporary\n");
    workspace
        .coordinator()
        .apply_create_link(&workspace.input(), |_| true)
        .unwrap();
    let repository = workspace.repository();
    let other = workspace.path("store/git/other");
    let _hook = on_execution_boundary(
        ExecutionBoundary::BeforeReplacementRenameRecheck,
        move || {
            let temporary = repository
                .load()
                .map_err(|error| std::io::Error::other(error.to_string()))?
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
            fs::remove_file(temporary.as_path())?;
            symlink(other, temporary.as_path())
        },
    );

    let result = workspace
        .coordinator()
        .apply_replace_link(&workspace.replacement_input(), |_| true)
        .unwrap();

    assert!(matches!(result, ReplaceLinkApplyResult::Uncertain { .. }));
    assert_eq!(
        fs::read_link(workspace.path("home/.gitconfig")).unwrap(),
        workspace.path("store/git/config")
    );
    assert_replacement_recheck_failure_retains_known(&workspace);
    assert_eq!(
        fs::read_link(recorded_replacement_temporary(&workspace).as_path()).unwrap(),
        workspace.path("store/git/other")
    );
}

#[cfg(unix)]
#[test]
fn replacement_rejects_a_parent_association_change_before_the_final_rename_recheck() {
    use crate::test_support::{ExecutionBoundary, on_execution_boundary};

    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "old source\n");
    workspace.write("store/git/replacement", "new source\n");
    workspace
        .coordinator()
        .apply_create_link(&workspace.input(), |_| true)
        .unwrap();
    let home = workspace.path("home");
    let detached = workspace.path("detached-home");
    let _hook = on_execution_boundary(
        ExecutionBoundary::BeforeReplacementRenameRecheck,
        move || {
            fs::rename(&home, &detached)?;
            fs::create_dir(&home)
        },
    );

    let result = workspace
        .coordinator()
        .apply_replace_link(&workspace.replacement_input(), |_| true)
        .unwrap();

    assert!(matches!(result, ReplaceLinkApplyResult::Uncertain { .. }));
    assert_eq!(
        fs::read_link(workspace.path("detached-home/.gitconfig")).unwrap(),
        workspace.path("store/git/config")
    );
    assert!(fs::symlink_metadata(workspace.path("home/.gitconfig")).is_err());
    assert_replacement_recheck_failure_retains_known(&workspace);
    let temporary = recorded_replacement_temporary(&workspace);
    let detached_temporary = workspace
        .path("detached-home")
        .join(temporary.as_path().file_name().unwrap());
    assert_eq!(
        fs::read_link(detached_temporary).unwrap(),
        workspace.path("store/git/replacement")
    );
}

#[cfg(unix)]
#[test]
fn same_source_ownership_handoff_records_no_temporary_and_commits_both_identities() {
    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "owned source\n");
    workspace
        .coordinator()
        .apply_create_link(&workspace.input(), |_| true)
        .unwrap();
    let replacement = workspace.ownership_input("base/git-config-renamed", "git/config");
    let repository = workspace.repository();
    let target = workspace.path("home/.gitconfig");
    let before = fs::read_link(&target).unwrap();

    let result = workspace
        .coordinator()
        .apply_replace_ownership_with_after_running(&replacement, |locked| {
            let _ = locked;
            let state = repository.load().unwrap();
            let (_, action) = state.active_operation().unwrap().actions().next().unwrap();
            assert_eq!(action.status(), ActionStatus::Running);
            assert_eq!(action.kind(), ActionKind::ReplaceOwnership);
            assert!(action.replacement_facts().is_none());
            assert_eq!(
                action.replaced_resource_id().unwrap().as_str(),
                "base/git-config"
            );
            assert_eq!(action.resource_id().as_str(), "base/git-config-renamed");
        })
        .unwrap();

    assert!(matches!(
        result,
        ReplaceOwnershipApplyResult::Applied { .. }
    ));
    assert_eq!(fs::read_link(&target).unwrap(), before);
    let state = repository.load().unwrap();
    assert!(state.active_operation().is_none());
    assert!(
        state
            .known()
            .get(&FullyQualifiedResourceId::parse("base/git-config").unwrap())
            .is_none()
    );
    let known = state
        .known()
        .get(&FullyQualifiedResourceId::parse("base/git-config-renamed").unwrap())
        .unwrap();
    assert_eq!(
        known.link_target().as_path().as_ref(),
        workspace.path("store/git/config")
    );
}

#[cfg(unix)]
#[test]
fn same_source_ownership_handoff_retains_an_uncertain_operation_when_recheck_loses_old_link() {
    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "owned source\n");
    workspace
        .coordinator()
        .apply_create_link(&workspace.input(), |_| true)
        .unwrap();
    let replacement = workspace.ownership_input("base/git-config-renamed", "git/config");
    let target = workspace.path("home/.gitconfig");

    let result = workspace
        .coordinator()
        .apply_replace_ownership_with_after_running(&replacement, |_| {
            fs::remove_file(&target).unwrap();
            fs::write(&target, "unmanaged replacement\n").unwrap();
        })
        .unwrap();

    assert!(matches!(
        result,
        ReplaceOwnershipApplyResult::Uncertain {
            error: ReplaceLinkExecutionError::PreconditionNoLongerHolds { .. }
        }
    ));
    assert_eq!(
        fs::read_to_string(&target).unwrap(),
        "unmanaged replacement\n"
    );
    let state = workspace.repository().load().unwrap();
    assert!(
        state
            .known()
            .get(&FullyQualifiedResourceId::parse("base/git-config").unwrap())
            .is_some()
    );
    assert!(
        state
            .known()
            .get(&FullyQualifiedResourceId::parse("base/git-config-renamed").unwrap())
            .is_none()
    );
    let (_, action) = state.active_operation().unwrap().actions().next().unwrap();
    assert_eq!(action.status(), ActionStatus::Uncertain);
}

#[cfg(unix)]
#[test]
fn changed_source_ownership_handoff_replaces_and_commits_both_identities() {
    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "old source\n");
    workspace.write("store/git/replacement", "new source\n");
    workspace
        .coordinator()
        .apply_create_link(&workspace.input(), |_| true)
        .unwrap();
    let replacement = workspace.ownership_input("base/git-config-renamed", "git/replacement");
    let result = workspace
        .coordinator()
        .apply_replace_ownership(&replacement, |_| true)
        .unwrap();
    assert!(matches!(
        result,
        ReplaceOwnershipApplyResult::Applied { .. }
    ));
    assert_eq!(
        fs::read_link(workspace.path("home/.gitconfig")).unwrap(),
        workspace.path("store/git/replacement")
    );
    let state = workspace.repository().load().unwrap();
    assert!(state.active_operation().is_none());
    assert!(
        state
            .known()
            .get(&FullyQualifiedResourceId::parse("base/git-config").unwrap())
            .is_none()
    );
    assert!(
        state
            .known()
            .get(&FullyQualifiedResourceId::parse("base/git-config-renamed").unwrap())
            .is_some()
    );
}

#[cfg(unix)]
#[test]
fn changed_source_ownership_handoff_records_running_before_replacement() {
    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "old source\n");
    workspace.write("store/git/replacement", "new source\n");
    workspace
        .coordinator()
        .apply_create_link(&workspace.input(), |_| true)
        .unwrap();
    let replacement = workspace.ownership_input("base/git-config-renamed", "git/replacement");
    let result = workspace
        .coordinator()
        .apply_replace_ownership_with_after_running(&replacement, |locked| {
            assert_eq!(
                locked
                    .state()
                    .active_operation()
                    .unwrap()
                    .actions()
                    .next()
                    .unwrap()
                    .1
                    .status(),
                ActionStatus::Running
            );
        })
        .unwrap();
    assert!(matches!(
        result,
        ReplaceOwnershipApplyResult::Applied { .. }
    ));
    assert_eq!(
        fs::read_link(workspace.path("home/.gitconfig")).unwrap(),
        workspace.path("store/git/replacement")
    );
    let state = workspace.repository().load().unwrap();
    assert!(
        state
            .known()
            .get(&FullyQualifiedResourceId::parse("base/git-config").unwrap())
            .is_none()
    );
    assert!(
        state
            .known()
            .get(&FullyQualifiedResourceId::parse("base/git-config-renamed").unwrap())
            .is_some()
    );
    assert!(state.active_operation().is_none());
}

#[cfg(unix)]
#[test]
fn relocation_creates_the_new_link_removes_the_old_link_and_commits_known() {
    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "owned source\n");
    workspace
        .coordinator()
        .apply_create_link(&workspace.input(), |_| true)
        .unwrap();
    fs::create_dir(workspace.path("home/.config")).unwrap();
    let relocation = workspace.relocation_input();

    let result = workspace
        .coordinator()
        .apply_relocate_link(&relocation, |plan| {
            assert_eq!(plan.actions()[0].kind(), ActionKind::RelocateLink);
            true
        })
        .unwrap();

    assert!(matches!(result, RelocateLinkApplyResult::Applied { .. }));
    assert!(!workspace.path("home/.gitconfig").exists());
    assert_eq!(
        fs::read_link(workspace.path("home/.config/gitconfig")).unwrap(),
        workspace.path("store/git/config")
    );
    let state = workspace.repository().load().unwrap();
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
fn relocate_keeps_the_old_link_when_the_new_link_changes_before_final_removal_recheck() {
    use crate::test_support::{ExecutionBoundary, on_execution_boundary};

    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "owned source\n");
    workspace
        .coordinator()
        .apply_create_link(&workspace.input(), |_| true)
        .unwrap();
    fs::create_dir(workspace.path("home/.config")).unwrap();
    let new_target = workspace.path("home/.config/gitconfig");
    let _hook = on_execution_boundary(ExecutionBoundary::BeforeRelocateRemovalRecheck, move || {
        fs::remove_file(&new_target)?;
        fs::write(&new_target, "substituted unmanaged target")
    });

    let result = workspace
        .coordinator()
        .apply_relocate_link(&workspace.relocation_input(), |_| true)
        .unwrap();

    assert!(matches!(result, RelocateLinkApplyResult::Uncertain { .. }));
    assert_eq!(
        fs::read_link(workspace.path("home/.gitconfig")).unwrap(),
        workspace.path("store/git/config")
    );
    assert_eq!(
        fs::read_to_string(workspace.path("home/.config/gitconfig")).unwrap(),
        "substituted unmanaged target"
    );
    assert_relocation_recheck_failure_retains_old_known(&workspace);
}

#[cfg(unix)]
#[test]
fn relocate_keeps_the_old_link_when_the_old_link_changes_before_final_removal_recheck() {
    use crate::test_support::{ExecutionBoundary, on_execution_boundary};
    use std::os::unix::fs::symlink;

    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "owned source\n");
    workspace.write("store/git/other", "unmanaged source\n");
    workspace
        .coordinator()
        .apply_create_link(&workspace.input(), |_| true)
        .unwrap();
    fs::create_dir(workspace.path("home/.config")).unwrap();
    let old_target = workspace.path("home/.gitconfig");
    let other = workspace.path("store/git/other");
    let _hook = on_execution_boundary(ExecutionBoundary::BeforeRelocateRemovalRecheck, move || {
        fs::remove_file(&old_target)?;
        symlink(other, old_target)
    });

    let result = workspace
        .coordinator()
        .apply_relocate_link(&workspace.relocation_input(), |_| true)
        .unwrap();

    assert!(matches!(result, RelocateLinkApplyResult::Uncertain { .. }));
    assert_eq!(
        fs::read_link(workspace.path("home/.gitconfig")).unwrap(),
        workspace.path("store/git/other")
    );
    assert_relocation_recheck_failure_retains_old_known(&workspace);
}

#[cfg(unix)]
#[test]
fn relocate_keeps_the_old_link_when_the_source_changes_before_final_removal_recheck() {
    use crate::test_support::{ExecutionBoundary, on_execution_boundary};
    use std::os::unix::fs::symlink;

    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "owned source\n");
    workspace.write("store/git/other", "substituted source\n");
    workspace
        .coordinator()
        .apply_create_link(&workspace.input(), |_| true)
        .unwrap();
    fs::create_dir(workspace.path("home/.config")).unwrap();
    let source = workspace.path("store/git/config");
    let other = workspace.path("store/git/other");
    let _hook = on_execution_boundary(ExecutionBoundary::BeforeRelocateRemovalRecheck, move || {
        fs::remove_file(&source)?;
        symlink(other, source)
    });

    let result = workspace
        .coordinator()
        .apply_relocate_link(&workspace.relocation_input(), |_| true)
        .unwrap();

    assert!(matches!(result, RelocateLinkApplyResult::Uncertain { .. }));
    assert_eq!(
        fs::read_link(workspace.path("home/.gitconfig")).unwrap(),
        workspace.path("store/git/config")
    );
    assert_relocation_recheck_failure_retains_old_known(&workspace);
}

#[cfg(unix)]
#[test]
fn relocate_keeps_the_old_link_when_the_new_parent_changes_before_final_removal_recheck() {
    use crate::test_support::{ExecutionBoundary, on_execution_boundary};

    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "owned source\n");
    workspace
        .coordinator()
        .apply_create_link(&workspace.input(), |_| true)
        .unwrap();
    fs::create_dir(workspace.path("home/.config")).unwrap();
    let parent = workspace.path("home/.config");
    let detached = workspace.path("home/detached-config");
    let _hook = on_execution_boundary(ExecutionBoundary::BeforeRelocateRemovalRecheck, move || {
        fs::rename(&parent, &detached)?;
        fs::create_dir(&parent)
    });

    let result = workspace
        .coordinator()
        .apply_relocate_link(&workspace.relocation_input(), |_| true)
        .unwrap();

    assert!(matches!(result, RelocateLinkApplyResult::Uncertain { .. }));
    assert_eq!(
        fs::read_link(workspace.path("home/.gitconfig")).unwrap(),
        workspace.path("store/git/config")
    );
    assert!(
        fs::symlink_metadata(workspace.path("home/detached-config/gitconfig"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_relocation_recheck_failure_retains_old_known(&workspace);
}

#[cfg(unix)]
#[test]
fn relocate_keeps_the_old_link_when_the_old_parent_changes_before_final_removal_recheck() {
    use crate::test_support::{ExecutionBoundary, on_execution_boundary};

    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "owned source\n");
    workspace
        .coordinator()
        .apply_create_link(&workspace.input(), |_| true)
        .unwrap();
    fs::create_dir(workspace.path("home/.config")).unwrap();
    let home = workspace.path("home");
    let detached = workspace.path("detached-home");
    let _hook = on_execution_boundary(ExecutionBoundary::BeforeRelocateRemovalRecheck, move || {
        fs::rename(&home, &detached)?;
        fs::create_dir(&home)
    });

    let result = workspace
        .coordinator()
        .apply_relocate_link(&workspace.relocation_input(), |_| true)
        .unwrap();

    assert!(matches!(result, RelocateLinkApplyResult::Uncertain { .. }));
    assert!(
        fs::symlink_metadata(workspace.path("detached-home/.gitconfig"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert!(!workspace.path("home/.gitconfig").exists());
    assert_relocation_recheck_failure_retains_old_known(&workspace);
}

#[cfg(unix)]
#[test]
fn coordinator_locks_plans_preflights_records_executes_and_commits_create() {
    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "[user]\nname = Example\n");
    let resolved = workspace.resolved_input();

    let result = workspace
        .coordinator()
        .apply_create_link(&resolved, |_| true)
        .unwrap();

    assert!(matches!(
        result,
        CreateLinkApplyResult::Applied { ref resource_id }
            if resource_id.as_str() == "workstation/git-config"
    ));
    let target = workspace.path("home/.gitconfig");
    assert!(
        fs::symlink_metadata(&target)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(
        fs::read_link(&target).unwrap(),
        workspace.path("store/git/config")
    );
    let state = workspace.repository().load().unwrap();
    assert!(state.active_operation().is_none());
    let known = state
        .known()
        .get(&FullyQualifiedResourceId::parse("workstation/git-config").unwrap())
        .unwrap();
    assert_eq!(known.target_path().as_ref(), target);
    assert_eq!(
        known.source_path().as_ref(),
        workspace.path("store/git/config")
    );
    assert_eq!(
        fs::read_to_string(workspace.path("store/git/config")).unwrap(),
        "[user]\nname = Example\n"
    );
}

#[cfg(windows)]
#[test]
fn windows_retained_token_create_commits_known_state_with_test_only_capability_override() {
    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "[user]\nname = Example\n");
    let resolved = workspace.input();
    let mut coordinator = workspace.coordinator();
    coordinator.force_capability_success_for_test();

    let result = coordinator.apply_create_link(&resolved, |_| true).unwrap();

    assert!(matches!(result, CreateLinkApplyResult::Applied { .. }));
    assert_eq!(
        fs::read_link(workspace.path("home/.gitconfig")).unwrap(),
        workspace.path("store/git/config")
    );
    let state = workspace.repository().load().unwrap();
    assert!(state.active_operation().is_none());
    assert!(
        state
            .known()
            .get(&FullyQualifiedResourceId::parse("base/git-config").unwrap())
            .is_some()
    );
}

#[cfg(windows)]
#[test]
fn windows_create_parent_moved_after_final_recheck_cannot_commit_handle_local_success() {
    use crate::test_support::{ExecutionBoundary, on_execution_boundary};

    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "source\n");
    let resolved = workspace.input();
    let home = workspace.path("home");
    let detached = workspace.path("detached-home");
    let _hook = on_execution_boundary(ExecutionBoundary::AfterFinalRecheck, move || {
        fs::rename(&home, &detached)?;
        fs::create_dir(&home)
    });
    let mut coordinator = workspace.coordinator();
    coordinator.force_capability_success_for_test();

    let result = coordinator.apply_create_link(&resolved, |_| true).unwrap();

    assert!(matches!(result, CreateLinkApplyResult::Uncertain { .. }));
    assert!(fs::symlink_metadata(workspace.path("home/.gitconfig")).is_err());
    assert_eq!(
        fs::read_link(workspace.path("detached-home/.gitconfig")).unwrap(),
        workspace.path("store/git/config")
    );
    let state = workspace.repository().load().unwrap();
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
}

#[cfg(windows)]
#[test]
fn windows_retained_token_replace_then_remove_commits_each_state_transition() {
    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "old\n");
    workspace.write("store/git/replacement", "new\n");
    let mut coordinator = workspace.coordinator();
    coordinator.force_capability_success_for_test();
    coordinator
        .apply_create_link(&workspace.input(), |_| true)
        .unwrap();

    let replaced = coordinator
        .apply_replace_link(&workspace.replacement_input(), |_| true)
        .unwrap();
    assert!(matches!(replaced, ReplaceLinkApplyResult::Applied { .. }));
    assert_eq!(
        fs::read_link(workspace.path("home/.gitconfig")).unwrap(),
        workspace.path("store/git/replacement")
    );
    let replaced_state = workspace.repository().load().unwrap();
    assert!(replaced_state.active_operation().is_none());
    assert_eq!(
        replaced_state
            .known()
            .get(&FullyQualifiedResourceId::parse("base/git-config").unwrap())
            .unwrap()
            .source_path()
            .as_ref(),
        workspace.path("store/git/replacement").as_path()
    );

    let removed = coordinator
        .apply_stale_link(&workspace.stale_input(), |_| true)
        .unwrap();
    assert!(matches!(
        removed,
        StaleLinkApplyResult::Applied {
            kind: ActionKind::RemoveLink,
            ..
        }
    ));
    assert!(fs::symlink_metadata(workspace.path("home/.gitconfig")).is_err());
    let state = workspace.repository().load().unwrap();
    assert!(state.active_operation().is_none());
    assert!(state.known().resources().next().is_none());
}

#[cfg(windows)]
#[test]
fn windows_retained_token_relocate_commits_new_target_state() {
    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "source\n");
    fs::create_dir(workspace.path("home/.config")).unwrap();
    let mut coordinator = workspace.coordinator();
    coordinator.force_capability_success_for_test();
    coordinator
        .apply_create_link(&workspace.input(), |_| true)
        .unwrap();

    let relocated = coordinator
        .apply_relocate_link(&workspace.relocation_input(), |_| true)
        .unwrap();

    assert!(matches!(relocated, RelocateLinkApplyResult::Applied { .. }));
    assert!(fs::symlink_metadata(workspace.path("home/.gitconfig")).is_err());
    assert_eq!(
        fs::read_link(workspace.path("home/.config/gitconfig")).unwrap(),
        workspace.path("store/git/config")
    );
    let state = workspace.repository().load().unwrap();
    assert!(state.active_operation().is_none());
    assert_eq!(
        state
            .known()
            .get(&FullyQualifiedResourceId::parse("base/git-config").unwrap())
            .unwrap()
            .target_path()
            .as_ref(),
        workspace.path("home/.config/gitconfig").as_path()
    );
}

#[cfg(windows)]
#[test]
fn windows_remove_sharing_denial_after_running_preserves_target_and_known_state() {
    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "source\n");
    let mut coordinator = workspace.coordinator();
    coordinator.force_capability_success_for_test();
    coordinator
        .apply_create_link(&workspace.input(), |_| true)
        .unwrap();
    let target = workspace.path("home/.gitconfig");
    let source = workspace.path("store/git/config");
    let (ready_tx, ready_rx) = mpsc::sync_channel(1);
    let (release_tx, release_rx) = mpsc::sync_channel(1);
    let mut holder = None;

    let result = coordinator
        .apply_stale_link_with_after_running(&workspace.stale_input(), |_| {
            let target = target.clone();
            holder = Some(std::thread::spawn(move || {
                let _held = hold_link_without_delete_sharing(target)?;
                ready_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                Ok::<_, std::io::Error>(())
            }));
            ready_rx.recv().unwrap();
        })
        .unwrap();

    release_tx.send(()).unwrap();
    holder.unwrap().join().unwrap().unwrap();
    assert!(matches!(result, StaleLinkApplyResult::Failed { .. }));
    assert_eq!(fs::read_link(&target).unwrap(), source);
    let state = workspace.repository().load().unwrap();
    assert!(state.active_operation().is_none());
    assert!(
        state
            .known()
            .get(&FullyQualifiedResourceId::parse("base/git-config").unwrap())
            .is_some()
    );
}

#[cfg(windows)]
#[test]
fn windows_replace_sharing_denial_after_running_preserves_target_and_known_state() {
    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "old\n");
    workspace.write("store/git/replacement", "new\n");
    let mut coordinator = workspace.coordinator();
    coordinator.force_capability_success_for_test();
    coordinator
        .apply_create_link(&workspace.input(), |_| true)
        .unwrap();
    let target = workspace.path("home/.gitconfig");
    let old_source = workspace.path("store/git/config");
    let (ready_tx, ready_rx) = mpsc::sync_channel(1);
    let (release_tx, release_rx) = mpsc::sync_channel(1);
    let mut holder = None;

    let result = coordinator
        .apply_replace_link_with_hooks(
            &workspace.replacement_input(),
            |_| true,
            |_| {
                let target = target.clone();
                holder = Some(std::thread::spawn(move || {
                    let _held = hold_link_without_delete_sharing(target)?;
                    ready_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                    Ok::<_, std::io::Error>(())
                }));
                ready_rx.recv().unwrap();
            },
        )
        .unwrap();

    release_tx.send(()).unwrap();
    holder.unwrap().join().unwrap().unwrap();
    assert!(matches!(result, ReplaceLinkApplyResult::Uncertain { .. }));
    assert_eq!(fs::read_link(&target).unwrap(), old_source);
    let state = workspace.repository().load().unwrap();
    let (_, action) = state.active_operation().unwrap().actions().next().unwrap();
    assert_eq!(action.status(), ActionStatus::Uncertain);
    let temporary = action.replacement_facts().unwrap().temporary_path().clone();
    assert_eq!(
        fs::read_link(temporary.as_path()).unwrap(),
        workspace.path("store/git/replacement")
    );
    assert_eq!(
        state
            .known()
            .get(&FullyQualifiedResourceId::parse("base/git-config").unwrap())
            .unwrap()
            .source_path()
            .as_ref(),
        workspace.path("store/git/config").as_path()
    );
    drop(state);

    let repository = workspace.repository();
    let mut locked = repository.acquire_exclusive().unwrap();
    assert!(
        !reconcile_active_operation_with_retained_token_capability_for_test(
            &mut locked,
            workspace.path("home").as_path(),
        )
        .unwrap()
    );
    assert!(locked.state().active_operation().is_none());
    assert!(fs::symlink_metadata(temporary.as_path()).is_err());
    assert_eq!(
        locked
            .state()
            .known()
            .get(&FullyQualifiedResourceId::parse("base/git-config").unwrap())
            .unwrap()
            .source_path()
            .as_ref(),
        workspace.path("store/git/config").as_path()
    );
}

#[cfg(windows)]
#[test]
fn windows_directory_link_replacement_sharing_denial_preserves_old_effect_and_known_state() {
    use crate::test_support::{ExecutionBoundary, on_execution_boundary};

    let workspace = TestWorkspace::new();
    fs::create_dir_all(workspace.path("store/old")).unwrap();
    fs::create_dir_all(workspace.path("store/new")).unwrap();
    fs::create_dir_all(workspace.path("home/.config")).unwrap();
    workspace.write(
        "config/environment.yaml",
        "schema_version: 2\ndefault_profile: base\nprofile_discovery:\n  paths: [../profiles]\nstores:\n  dotfiles:\n    type: local\n    properties:\n      path: ../store\n",
    );
    let profile = |source: &str| {
        format!(
            "schema_version: {CURRENT_MANAGED_GENERATION}\nid: base\nresources:\n  nvim:\n    type: file\n    properties:\n      kind: directory\n      operation: link\n      source:\n        store: dotfiles\n        path: {source}\n      target: ~/.config/nvim\n"
        )
    };
    workspace.write("profiles/base.yaml", &profile("old"));
    let request = crate::application::queries::DeclarationRequest {
        context: ResolverContext::new(
            workspace.path("home"),
            workspace.path("config/loadout.yaml"),
            workspace.path("config/environment.yaml"),
            workspace.path("state"),
        )
        .unwrap(),
        root: None,
    };
    apply_request(&request, |_| true).unwrap();
    workspace.write("profiles/base.yaml", &profile("new"));

    let target = workspace.path("home/.config/nvim");
    let held = Rc::new(RefCell::new(None));
    let held_by_hook = Rc::clone(&held);
    let target_by_hook = target.clone();
    let _hook = on_execution_boundary(
        ExecutionBoundary::BeforeReplacementRenameRecheck,
        move || {
            *held_by_hook.borrow_mut() =
                Some(hold_link_without_delete_sharing(target_by_hook.clone())?);
            Ok(())
        },
    );
    let failure = apply_request(&request, |_| true).unwrap_err();
    assert_eq!(failure.stage, ApplyStage::Execution);
    assert_eq!(fs::read_link(&target).unwrap(), workspace.path("store/old"));

    let state = workspace.repository().load().unwrap();
    let (_, action) = state.active_operation().unwrap().actions().next().unwrap();
    assert_eq!(action.kind(), ActionKind::ReplaceDirectoryLink);
    assert_eq!(action.status(), ActionStatus::Uncertain);
    let temporary = action
        .directory_link_facts()
        .unwrap()
        .temporary_path()
        .unwrap()
        .clone();
    assert_eq!(
        fs::read_link(temporary.as_ref()).unwrap(),
        workspace.path("store/new")
    );
    let resource_id = FullyQualifiedResourceId::parse("base/nvim").unwrap();
    assert_eq!(
        directory_link_source(state.known().get_variant(&resource_id).unwrap()).as_ref(),
        workspace.path("store/old").as_path()
    );
    drop(state);

    held.borrow_mut().take();
    let repository = workspace.repository();
    let mut locked = repository.acquire_exclusive().unwrap();
    assert!(!reconcile_active_operation(&mut locked, workspace.path("home").as_path()).unwrap());
    assert!(locked.state().active_operation().is_none());
    assert!(fs::symlink_metadata(temporary.as_ref()).is_err());
    assert_eq!(
        directory_link_source(locked.state().known().get_variant(&resource_id).unwrap(),).as_ref(),
        workspace.path("store/old").as_path()
    );
}

#[cfg(windows)]
#[test]
fn windows_directory_link_removal_sharing_denial_preserves_the_link_and_known_state() {
    use crate::test_support::{ExecutionBoundary, on_execution_boundary};

    let workspace = TestWorkspace::new();
    fs::create_dir_all(workspace.path("store/nvim")).unwrap();
    fs::create_dir_all(workspace.path("home/.config")).unwrap();
    workspace.write(
        "config/environment.yaml",
        "schema_version: 2\ndefault_profile: base\nprofile_discovery:\n  paths: [../profiles]\nstores:\n  dotfiles:\n    type: local\n    properties:\n      path: ../store\n",
    );
    workspace.write(
        "profiles/base.yaml",
        current_profile!("\nid: base\nresources:\n  nvim:\n    type: file\n    properties:\n      kind: directory\n      operation: link\n      source:\n        store: dotfiles\n        path: nvim\n      target: ~/.config/nvim\n"),
    );
    let request = crate::application::queries::DeclarationRequest {
        context: ResolverContext::new(
            workspace.path("home"),
            workspace.path("config/loadout.yaml"),
            workspace.path("config/environment.yaml"),
            workspace.path("state"),
        )
        .unwrap(),
        root: None,
    };
    apply_request(&request, |_| true).unwrap();
    workspace.write(
        "profiles/base.yaml",
        current_profile!("\nid: base\nresources: {}\n"),
    );

    let target = workspace.path("home/.config/nvim");
    let held = Rc::new(RefCell::new(None));
    let held_by_hook = Rc::clone(&held);
    let target_by_hook = target.clone();
    let _hook = on_execution_boundary(ExecutionBoundary::BeforeDirectoryRemoval, move || {
        *held_by_hook.borrow_mut() =
            Some(hold_link_without_delete_sharing(target_by_hook.clone())?);
        Ok(())
    });
    let failure = apply_request(&request, |_| true).unwrap_err();
    assert_eq!(failure.stage, ApplyStage::Execution);
    assert_eq!(
        fs::read_link(&target).unwrap(),
        workspace.path("store/nvim")
    );

    let state = workspace.repository().load().unwrap();
    assert!(state.active_operation().is_none());
    assert!(
        state
            .known()
            .get_variant(&FullyQualifiedResourceId::parse("base/nvim").unwrap())
            .is_some()
    );
    held.borrow_mut().take();
}

#[cfg(windows)]
#[test]
fn windows_directory_link_create_acl_denial_after_running_leaves_known_empty() {
    use crate::test_support::{ExecutionBoundary, on_execution_boundary};

    let workspace = TestWorkspace::new();
    fs::create_dir_all(workspace.path("store/nvim")).unwrap();
    fs::create_dir_all(workspace.path("home/.config")).unwrap();
    workspace.write(
        "config/environment.yaml",
        "schema_version: 2\ndefault_profile: base\nprofile_discovery:\n  paths: [../profiles]\nstores:\n  dotfiles:\n    type: local\n    properties:\n      path: ../store\n",
    );
    workspace.write(
        "profiles/base.yaml",
        current_profile!("\nid: base\nresources:\n  nvim:\n    type: file\n    properties:\n      kind: directory\n      operation: link\n      source:\n        store: dotfiles\n        path: nvim\n      target: ~/.config/nvim\n"),
    );
    let request = crate::application::queries::DeclarationRequest {
        context: ResolverContext::new(
            workspace.path("home"),
            workspace.path("config/loadout.yaml"),
            workspace.path("config/environment.yaml"),
            workspace.path("state"),
        )
        .unwrap(),
        root: None,
    };
    let parent = workspace.path("home/.config");
    let identity = current_windows_identity().unwrap();
    let parent_by_hook = parent.clone();
    let identity_by_hook = identity.clone();
    let _hook = on_execution_boundary(ExecutionBoundary::AfterFinalRecheck, move || {
        deny_directory_creation(&parent_by_hook, &identity_by_hook)
    });
    let failure = apply_request(&request, |_| true).unwrap_err();
    remove_directory_creation_denial(&parent, &identity).unwrap();

    assert_eq!(failure.stage, ApplyStage::Execution);
    assert!(fs::symlink_metadata(workspace.path("home/.config/nvim")).is_err());
    let state = workspace.repository().load().unwrap();
    assert!(state.active_operation().is_none());
    assert!(state.known().resources().next().is_none());
}

#[cfg(windows)]
fn directory_link_source(resource: &KnownResource) -> &ResolvedPath {
    match resource {
        KnownResource::DirectoryLink(resource) => resource.source_path(),
        KnownResource::FileLink(_) | KnownResource::FileCopy(_) => {
            panic!("expected a directory-link Known resource")
        }
    }
}

#[cfg(windows)]
fn current_windows_identity() -> std::io::Result<String> {
    let output = Command::new("whoami").output()?;
    if !output.status.success() {
        return Err(std::io::Error::other("whoami failed"));
    }
    String::from_utf8(output.stdout)
        .map(|identity| identity.trim().to_owned())
        .map_err(std::io::Error::other)
}

#[cfg(windows)]
fn deny_directory_creation(parent: &std::path::Path, identity: &str) -> std::io::Result<()> {
    run_icacls(parent, ["/deny", &format!("{identity}:(WD,AD)")])
}

#[cfg(windows)]
fn remove_directory_creation_denial(
    parent: &std::path::Path,
    identity: &str,
) -> std::io::Result<()> {
    run_icacls(parent, ["/remove:d", identity])
}

#[cfg(windows)]
fn run_icacls<'a>(
    parent: &std::path::Path,
    arguments: impl IntoIterator<Item = &'a str>,
) -> std::io::Result<()> {
    let output = Command::new("icacls")
        .arg(parent)
        .args(arguments)
        .output()?;
    if output.status.success() {
        Ok(())
    } else {
        Err(std::io::Error::other(format!(
            "icacls failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )))
    }
}

// Requires the supported Unix create path; Windows proves preflight rejection separately.
#[cfg(unix)]
#[test]
fn running_is_durable_before_executor_recheck_and_an_uncertain_result_is_retained() {
    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "[user]\nname = Example\n");
    let resolved = workspace.input();
    let repository = workspace.repository();
    let target = workspace.path("home/.gitconfig");

    let result = workspace
        .coordinator()
        .apply_create_link_with_after_running(&resolved, |_| {
            let state = repository.load().unwrap();
            let operation = state.active_operation().unwrap();
            let (_, action) = operation.actions().next().unwrap();
            assert_eq!(action.status(), ActionStatus::Running);
            assert!(state.known().resources().next().is_none());
            fs::write(&target, "appeared after planning\n").unwrap();
        })
        .unwrap();

    assert!(matches!(result, CreateLinkApplyResult::Uncertain { .. }));
    assert_eq!(
        fs::read_to_string(workspace.path("home/.gitconfig")).unwrap(),
        "appeared after planning\n"
    );
    let state = workspace.repository().load().unwrap();
    assert!(state.known().resources().next().is_none());
    let operation = state.active_operation().unwrap();
    let (_, action) = operation.actions().next().unwrap();
    assert_eq!(action.status(), ActionStatus::Uncertain);
    assert_eq!(
        fs::read_to_string(workspace.path("store/git/config")).unwrap(),
        "[user]\nname = Example\n"
    );
}

#[cfg(unix)]
#[test]
fn successful_create_with_a_failed_state_commit_retains_the_link_and_running_operation() {
    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "[user]\nname = Example\n");
    let resolved = workspace.input();
    let target = workspace.path("home/.gitconfig");

    let error = workspace
        .coordinator()
        .apply_create_link_with_after_running(&resolved, |locked| {
            locked.fail_next_commit_at(CommitStage::CreateTemporary);
        })
        .unwrap_err();

    assert!(matches!(
        error,
        ApplyError::State(StateRepositoryError::Commit(CommitError::Injected {
            stage: CommitStage::CreateTemporary
        }))
    ));
    assert!(
        fs::symlink_metadata(&target)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(
        fs::read_link(&target).unwrap(),
        resolved.desired().resources()[0]
            .link_target()
            .as_path()
            .as_ref()
    );
    let state = workspace.repository().load().unwrap();
    assert!(state.known().resources().next().is_none());
    let operation = state.active_operation().unwrap();
    let (_, action) = operation.actions().next().unwrap();
    assert_eq!(action.status(), ActionStatus::Running);
    assert_eq!(
        fs::read_to_string(workspace.path("store/git/config")).unwrap(),
        "[user]\nname = Example\n"
    );
}

#[cfg(unix)]
#[test]
fn native_create_final_recheck_does_not_adopt_a_matching_external_link() {
    use crate::test_support::{ExecutionBoundary, on_execution_boundary};
    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "source");
    let resolved = workspace.input();
    let target = workspace.path("home/.gitconfig");
    let source = workspace.verified_source().path().clone();
    let _hook = on_execution_boundary(ExecutionBoundary::BeforeFinalRecheck, move || {
        std::os::unix::fs::symlink(source.as_ref(), target)
    });
    let result = workspace
        .coordinator()
        .apply_create_link(&resolved, |_| true)
        .unwrap();
    assert!(matches!(result, CreateLinkApplyResult::Uncertain { .. }));
    let state = workspace.repository().load().unwrap();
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
    assert!(
        fs::symlink_metadata(workspace.path("home/.gitconfig"))
            .unwrap()
            .is_symlink()
    );
}

#[cfg(unix)]
#[test]
fn native_create_after_final_recheck_matching_external_link_is_not_adopted() {
    use crate::test_support::{ExecutionBoundary, on_execution_boundary};
    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "source");
    let resolved = workspace.input();
    let target = workspace.path("home/.gitconfig");
    let source = workspace.verified_source().path().clone();
    let repository = workspace.repository();
    let _hook = on_execution_boundary(ExecutionBoundary::AfterFinalRecheck, move || {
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
        std::os::unix::fs::symlink(source.as_ref(), target)
    });
    let result = workspace
        .coordinator()
        .apply_create_link(&resolved, |_| true)
        .unwrap();
    let CreateLinkApplyResult::Uncertain {
        error:
            CreateLinkExecutionError::CreateAttemptFailed {
                source, aftermath, ..
            },
    } = result
    else {
        panic!("a failed create must not adopt the external matching link: {result:?}");
    };
    assert_eq!(source.kind(), std::io::ErrorKind::AlreadyExists);
    assert!(matches!(aftermath, TargetObservation::ExpectedLink { .. }));
    let state = workspace.repository().load().unwrap();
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
    assert_eq!(
        fs::read_link(workspace.path("home/.gitconfig")).unwrap(),
        workspace.verified_source().path().as_ref()
    );
    assert_eq!(
        fs::read_to_string(workspace.path("store/git/config")).unwrap(),
        "source"
    );
    let recovery_error = workspace
        .coordinator()
        .apply_create_link(&resolved, |_| panic!("recovery must block planning"))
        .unwrap_err();
    assert!(matches!(recovery_error, ApplyError::RecoveryRequired));
    let state = workspace.repository().load().unwrap();
    let (_, action) = state.active_operation().unwrap().actions().next().unwrap();
    assert_eq!(action.status(), ActionStatus::Uncertain);
    assert!(state.known().resources().next().is_none());
}

#[cfg(unix)]
#[test]
fn native_create_error_after_effect_remains_uncertain_despite_matching_postcondition() {
    use crate::test_support::{ExecutionBoundary, on_execution_boundary};
    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "source");
    let resolved = workspace.input();
    let repository = workspace.repository();
    let _hook = on_execution_boundary(ExecutionBoundary::AfterMutationAttempt, move || {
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
        Err(std::io::Error::other("injected error after real create"))
    });
    let result = workspace
        .coordinator()
        .apply_create_link(&resolved, |_| true)
        .unwrap();
    assert!(matches!(result, CreateLinkApplyResult::Uncertain { .. }));
    let state = workspace.repository().load().unwrap();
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
    assert_eq!(
        fs::read_link(workspace.path("home/.gitconfig")).unwrap(),
        workspace.verified_source().path().as_ref()
    );
}

#[cfg(unix)]
#[test]
fn native_create_parent_moved_after_recheck_cannot_commit_handle_local_success() {
    use crate::test_support::{ExecutionBoundary, on_execution_boundary};
    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "source");
    let resolved = workspace.input();
    let home = workspace.path("home");
    let detached = workspace.path("detached");
    let _hook = on_execution_boundary(ExecutionBoundary::AfterFinalRecheck, move || {
        fs::rename(&home, &detached)?;
        fs::create_dir(&home)
    });
    let result = workspace
        .coordinator()
        .apply_create_link(&resolved, |_| true)
        .unwrap();
    assert!(matches!(result, CreateLinkApplyResult::Uncertain { .. }));
    assert!(
        fs::symlink_metadata(workspace.path("detached/.gitconfig"))
            .unwrap()
            .is_symlink()
    );
    assert!(!workspace.path("home/.gitconfig").exists());
    let state = workspace.repository().load().unwrap();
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
}

#[cfg(unix)]
#[test]
fn stale_owned_link_removal_removes_the_link_and_commits_known() {
    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "[user]\nname = Example\n");
    let current = workspace.input();
    workspace
        .coordinator()
        .apply_create_link(&current, |_| true)
        .unwrap();
    let stale = workspace.stale_input();

    let result = workspace
        .coordinator()
        .apply_stale_link(&stale, |plan| {
            assert_eq!(plan.actions()[0].kind(), ActionKind::RemoveLink);
            true
        })
        .unwrap();

    assert!(matches!(
        result,
        StaleLinkApplyResult::Applied {
            kind: ActionKind::RemoveLink,
            ..
        }
    ));
    let target = workspace.path("home/.gitconfig");
    assert!(!target.exists());
    assert!(
        fs::symlink_metadata(workspace.path("home"))
            .unwrap()
            .is_dir()
    );
    assert_eq!(
        fs::read_to_string(workspace.path("store/git/config")).unwrap(),
        "[user]\nname = Example\n"
    );
    let state = workspace.repository().load().unwrap();
    assert!(state.known().resources().next().is_none());
    assert!(state.active_operation().is_none());
}

#[cfg(unix)]
#[test]
fn stale_missing_target_forgets_only_its_known_record() {
    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "[user]\nname = Example\n");
    let current = workspace.input();
    workspace
        .coordinator()
        .apply_create_link(&current, |_| true)
        .unwrap();
    fs::remove_file(workspace.path("home/.gitconfig")).unwrap();
    let stale = workspace.stale_input();

    let result = workspace
        .coordinator()
        .apply_stale_link(&stale, |plan| {
            assert_eq!(plan.actions()[0].kind(), ActionKind::ForgetMissing);
            true
        })
        .unwrap();

    assert!(matches!(
        result,
        StaleLinkApplyResult::Applied {
            kind: ActionKind::ForgetMissing,
            ..
        }
    ));
    assert!(!workspace.path("home/.gitconfig").exists());
    assert_eq!(
        fs::read_to_string(workspace.path("store/git/config")).unwrap(),
        "[user]\nname = Example\n"
    );
    let state = workspace.repository().load().unwrap();
    assert!(state.known().resources().next().is_none());
    assert!(state.active_operation().is_none());
}

#[cfg(unix)]
#[test]
fn forget_missing_rechecks_after_running_and_retains_known_when_a_target_appears() {
    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "owned source\n");
    let current = workspace.input();
    workspace
        .coordinator()
        .apply_create_link(&current, |_| true)
        .unwrap();
    let target = workspace.path("home/.gitconfig");
    fs::remove_file(&target).unwrap();
    let stale = workspace.stale_input();

    let result = workspace
        .coordinator()
        .apply_stale_link_with_after_running(&stale, |_| {
            fs::write(&target, "appeared after planning\n").unwrap();
        })
        .unwrap();

    assert!(matches!(result, StaleLinkApplyResult::Failed { .. }));
    assert_eq!(
        fs::read_to_string(&target).unwrap(),
        "appeared after planning\n"
    );
    let state = workspace.repository().load().unwrap();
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
fn stale_remove_records_running_before_removing_the_link() {
    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "owned source\n");
    let current = workspace.input();
    workspace
        .coordinator()
        .apply_create_link(&current, |_| true)
        .unwrap();
    let stale = workspace.stale_input();

    let result = workspace
        .coordinator()
        .apply_stale_link_with_after_running(&stale, |locked| {
            assert_eq!(
                locked
                    .state()
                    .active_operation()
                    .unwrap()
                    .actions()
                    .next()
                    .unwrap()
                    .1
                    .status(),
                ActionStatus::Running
            );
        })
        .unwrap();

    assert!(matches!(
        result,
        StaleLinkApplyResult::Applied {
            kind: ActionKind::RemoveLink,
            ..
        }
    ));
    let target = workspace.path("home/.gitconfig");
    assert!(!target.exists());
    let state = workspace.repository().load().unwrap();
    assert!(
        state
            .known()
            .get(&FullyQualifiedResourceId::parse("base/git-config").unwrap())
            .is_none()
    );
    assert!(state.active_operation().is_none());
}

#[cfg(unix)]
#[test]
fn directory_executor_recheck_error_is_failed_when_the_recorded_precondition_remains() {
    use crate::application::dispatch::ResourceExecutionError;
    use crate::executor::directory_link::DirectoryLinkExecutionError;
    use std::os::unix::fs::symlink;

    let workspace = TestWorkspace::new();
    fs::create_dir_all(workspace.path("store/old")).unwrap();
    fs::create_dir_all(workspace.path("store/new")).unwrap();
    fs::create_dir_all(workspace.path("home/.config")).unwrap();
    let target = ResolvedPath::new(workspace.path("home/.config/nvim")).unwrap();
    let temporary = ResolvedPath::new(workspace.path("home/.config/.nvim.tmp")).unwrap();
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
    let recorded = RecordedAction::from_persisted_directory_link(
        ActionKind::ReplaceDirectoryLink,
        old.resource_id().clone(),
        Some(old),
        Some(final_effect),
        None,
        Some(temporary),
        TargetCondition::ExpectedDirectoryLink {
            target_path: target.clone(),
            link_target: LinkTarget::new(ResolvedPath::new(workspace.path("store/old")).unwrap()),
        },
        TargetCondition::ExpectedDirectoryLink {
            target_path: target.clone(),
            link_target: LinkTarget::new(ResolvedPath::new(workspace.path("store/new")).unwrap()),
        },
        ActionStatus::Running,
    )
    .unwrap();
    assert_eq!(
        classify_resource_execution_error(
            workspace.path("home").as_path(),
            &recorded,
            &ResourceExecutionError::DirectoryLink(DirectoryLinkExecutionError::InvalidRecord),
        ),
        ExecutionClassification::Failed
    );

    let stale = KnownDirectoryLink::new(
        FullyQualifiedResourceId::parse("base/stale-nvim").unwrap(),
        ResolvedPath::new(workspace.path("store/old")).unwrap(),
        target.clone(),
        LinkTarget::new(ResolvedPath::new(workspace.path("store/old")).unwrap()),
    )
    .unwrap();
    let forget = RecordedAction::from_persisted_directory_link(
        ActionKind::ForgetMissing,
        stale.resource_id().clone(),
        Some(stale.clone()),
        None,
        None,
        None,
        TargetCondition::Missing {
            target_path: target.clone(),
        },
        TargetCondition::Missing {
            target_path: target.clone(),
        },
        ActionStatus::Running,
    )
    .unwrap();
    assert_eq!(
        recovery_decision(
            &FileLinkInspector::new(workspace.path("home").as_path()).unwrap(),
            &forget,
        )
        .unwrap(),
        RecoveryDecision::Failed
    );
}
