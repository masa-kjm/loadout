use super::super::*;
use super::fixtures::TestWorkspace;
use crate::domain::desired::ResolvedDesired;
use crate::domain::file_link::ResolvedFileLink;
use crate::domain::ids::ProfileId;
#[cfg(unix)]
use crate::resolver::ResolverContext;
#[cfg(unix)]
use crate::schema_generation::CURRENT_MANAGED_GENERATION;
use crate::schema_generation::current_profile;
use std::collections::BTreeMap;
use std::fs;

#[cfg(unix)]
#[test]
fn directory_link_noop_revalidates_source_before_confirmation_or_operation_creation() {
    let workspace = TestWorkspace::new();
    let source = workspace.path("store/nvim");
    let target = workspace.path("home/.config/nvim");
    fs::create_dir_all(&source).unwrap();
    fs::create_dir_all(target.parent().unwrap()).unwrap();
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
    assert_eq!(fs::read_link(&target).unwrap(), source);
    let before_state = fs::read(workspace.path("state/state.json")).unwrap();
    let known_before = workspace.repository().load().unwrap().known().clone();

    let failure = apply_request_with_after_planning_hook(
        &request,
        |_| panic!("preflight must reject the changed source before confirmation"),
        |plan| {
            assert_eq!(plan.resource_actions().len(), 1);
            assert_eq!(plan.resource_actions()[0].kind(), ActionKind::Noop);
            fs::remove_dir(&source).unwrap();
        },
    )
    .unwrap_err();

    assert_eq!(failure.stage, ApplyStage::Preflight);
    assert_eq!(
        failure.affected_action,
        Some(ApplyAction {
            action_id: None,
            resource_id: FullyQualifiedResourceId::parse("base/nvim").unwrap(),
            kind: ActionKind::Noop,
        })
    );
    assert_eq!(failure.operation, Some(OperationOutcome::Absent));
    assert_eq!(fs::read_link(&target).unwrap(), source);
    let state = workspace.repository().load().unwrap();
    assert!(state.active_operation().is_none());
    assert_eq!(state.known(), &known_before);
    assert_eq!(
        fs::read(workspace.path("state/state.json")).unwrap(),
        before_state
    );
}

#[cfg(unix)]
#[test]
fn opposite_recorded_order_blocks_without_a_new_operation_or_target_change() {
    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "source\n");
    let request = workspace.request(&[]);
    let profile = |a_after: &str, b_after: &str| {
        format!(
            "schema_version: {CURRENT_MANAGED_GENERATION}\nid: base\nstages:\n  a: {{ after: [{a_after}] }}\n  b: {{ after: [{b_after}] }}\nresources:\n  a-item:\n    type: file\n    stage: a\n    properties:\n      kind: file\n      operation: link\n      source: {{ store: dotfiles, path: git/config }}\n      target: ~/.a\n  b-item:\n    type: file\n    stage: b\n    properties:\n      kind: file\n      operation: link\n      source: {{ store: dotfiles, path: git/config }}\n      target: ~/.b\n"
        )
    };
    workspace.write("profiles/base.yaml", &profile("", "a"));
    apply_request(&request, |_| true).unwrap();
    let before = workspace.target_and_state_snapshot();

    workspace.write("profiles/base.yaml", &profile("b", ""));
    let plan = crate::application::queries::plan_request(&request).unwrap();
    assert!(!plan.plan.is_executable());
    assert!(plan.plan.diagnostics().iter().any(|diagnostic| matches!(
        diagnostic,
        crate::domain::diagnostic::Diagnostic::RecordedOrderConflict { rebuild_set, .. }
            if rebuild_set == &[FullyQualifiedResourceId::parse("base/a-item").unwrap(), FullyQualifiedResourceId::parse("base/b-item").unwrap()]
    )));
    assert!(matches!(
        apply_request(&request, |_| true).unwrap(),
        ApplyReport::Blocked { .. }
    ));
    assert_eq!(workspace.target_and_state_snapshot(), before);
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
fn dry_run_leaves_active_operation_untouched_even_while_exclusive_lock_is_held() {
    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "source\n");
    let request = workspace.request(&[("a", "a"), ("b", "b")]);
    let resolved = crate::application::queries::resolve_request(&request).unwrap();
    let mut locked = workspace.repository().acquire_exclusive().unwrap();
    let actions = resolved
        .desired()
        .resources()
        .iter()
        .cloned()
        .map(PlannedAction::create_link)
        .collect::<Vec<_>>();
    let ids = locked
        .begin_actions(desired_hash(resolved.desired()).unwrap(), &actions)
        .unwrap();
    locked.mark_running(&ids[0]).unwrap();
    let before = fs::read(workspace.path("state/state.json")).unwrap();
    let entries = fs::read_dir(workspace.path("state")).unwrap().count();
    let snapshot = workspace.snapshot();
    let _read_only = crate::test_support::forbid_mutation();
    let report = dry_run(&request).unwrap();
    assert_eq!(workspace.snapshot(), snapshot);
    assert_eq!(report.plan.actions().len(), 2);
    assert!(report.plan.is_executable());
    assert_eq!(
        fs::read(workspace.path("state/state.json")).unwrap(),
        before
    );
    assert_eq!(
        fs::read_dir(workspace.path("state")).unwrap().count(),
        entries
    );
    assert_eq!(fs::read_dir(workspace.path("home")).unwrap().count(), 0);
}

#[test]
fn lock_and_invalid_state_fail_before_resolution_or_home_observation() {
    let workspace = TestWorkspace::new();
    let request = workspace.request(&[]);
    fs::remove_dir(workspace.path("home")).unwrap();
    workspace.write("config/environment.yaml", "invalid");
    let locked = workspace.repository().acquire_exclusive().unwrap();
    let failure = apply_request(&request, |_| panic!("no confirmation")).unwrap_err();
    assert_eq!(failure.stage, ApplyStage::LockAndState);
    assert!(failure.operation.is_none());
    assert!(failure.affected_action.is_none());
    assert!(failure.commit_failure.is_none());
    assert!(matches!(
        failure.cause,
        ApplyFailureCause::Lifecycle(ApplyError::State(
            StateRepositoryError::LockContended { .. }
        ))
    ));
    drop(locked);
    workspace.write("state/state.json", "invalid");
    let failure = apply_request(&request, |_| panic!("no confirmation")).unwrap_err();
    assert_eq!(failure.stage, ApplyStage::LockAndState);
    assert!(failure.operation.is_none());
    assert!(failure.affected_action.is_none());
    assert!(failure.commit_failure.is_none());
    assert_eq!(
        fs::read_to_string(workspace.path("state/state.json")).unwrap(),
        "invalid"
    );
}

#[test]
fn noncurrent_profile_schemas_fail_before_state_creation_lock_or_source_resolution() {
    for schema_version in [3, 99] {
        let workspace = TestWorkspace::new();
        let request = workspace.request(&[("item", "target")]);
        workspace.write(
            "profiles/base.yaml",
            &format!("schema_version: {schema_version}\nid: base\nresources: {{}}\n"),
        );
        fs::remove_dir_all(workspace.path("store")).unwrap();
        let before = workspace.snapshot();
        let _no_mutation = crate::test_support::forbid_mutation();

        let failure = apply_request(&request, |_| panic!("no confirmation")).unwrap_err();

        assert_eq!(failure.stage, ApplyStage::LockAndState);
        assert!(matches!(
            failure.cause,
            ApplyFailureCause::Input(crate::application::queries::QueryError::Resolution(
                crate::resolver::ResolverError::InvalidProfileSchema { .. }
            ))
        ));
        assert_eq!(workspace.snapshot(), before);
        assert!(!workspace.path("state").exists());
    }
}

#[test]
fn dry_run_with_absent_state_has_no_write_or_lock_boundary_calls() {
    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "source\n");
    let request = workspace.request(&[("a", "a")]);
    let before = workspace.snapshot();
    let _read_only = crate::test_support::forbid_mutation();
    let report = dry_run(&request).unwrap();
    assert!(report.plan.is_executable());
    assert_eq!(workspace.snapshot(), before);
    assert!(!workspace.path("state").exists());
}

#[cfg(unix)]
#[test]
fn diff_observes_known_targets_without_reading_missing_configuration_or_sources() {
    use std::os::unix::fs::symlink;
    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "source\n");
    fs::create_dir(workspace.path("home/parent")).unwrap();
    let request = workspace.request(&[
        ("expected", "expected"),
        ("missing", "missing"),
        ("wrong", "wrong"),
        ("file", "file"),
        ("unsafe", "parent/unsafe"),
    ]);
    apply_request(&request, |_| true).unwrap();
    fs::remove_file(workspace.path("home/missing")).unwrap();
    fs::remove_file(workspace.path("home/wrong")).unwrap();
    symlink(workspace.path("other"), workspace.path("home/wrong")).unwrap();
    fs::remove_file(workspace.path("home/file")).unwrap();
    workspace.write("home/file", "unmanaged");
    fs::rename(
        workspace.path("home/parent"),
        workspace.path("moved-parent"),
    )
    .unwrap();
    fs::remove_file(workspace.path("store/git/config")).unwrap();
    fs::remove_file(workspace.path("config/environment.yaml")).unwrap();
    fs::remove_file(workspace.path("profiles/base.yaml")).unwrap();
    let before = workspace.snapshot();
    let _read_only = crate::test_support::forbid_mutation();
    let report = crate::application::queries::diff(
        request.context.home_directory(),
        &workspace.repository(),
    )
    .unwrap();
    let observations = report
        .resources
        .iter()
        .filter_map(|resource| match &resource.actual {
            crate::application::queries::StatusActual::Available(
                crate::domain::actual::ActualResource::FileLink(actual),
            ) => Some((resource.resource_id.as_str(), actual.observation())),
            _ => None,
        })
        .collect::<BTreeMap<_, _>>();
    assert!(matches!(
        observations["base/expected"],
        TargetObservation::ExpectedLink { .. }
    ));
    assert!(matches!(
        observations["base/missing"],
        TargetObservation::Missing
    ));
    assert!(matches!(
        observations["base/wrong"],
        TargetObservation::OtherLink { .. }
    ));
    assert!(matches!(
        observations["base/file"],
        TargetObservation::OtherEntry { .. }
    ));
    assert!(matches!(
        observations["base/unsafe"],
        TargetObservation::UnsafePath { .. }
    ));
    assert_eq!(workspace.snapshot(), before);
}

#[test]
fn validate_all_reports_each_root_and_retains_independent_resolution_errors() {
    use crate::application::queries::*;
    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "source\n");
    let request = workspace.request(&[("a", "a")]);
    workspace.write(
        "profiles/other.yaml",
        current_profile!("\nid: other\nincludes: [{id: missing}]\nresources: {}\n"),
    );
    let before = workspace.snapshot();
    let _read_only = crate::test_support::forbid_mutation();
    let _no_targets = crate::test_support::forbid_target_inspection();
    let report = validate(&ValidationRequest {
        context: request.context.clone(),
        selection: ValidationSelection::All,
    })
    .unwrap();
    assert_eq!(report.profiles.len(), 2);
    assert_eq!(report.profiles[0].0.as_str(), "base");
    assert!(report.profiles[0].1.is_ok());
    assert_eq!(report.profiles[1].0.as_str(), "other");
    assert!(report.profiles[1].1.is_err());
    let selected = validate(&ValidationRequest {
        context: request.context.clone(),
        selection: ValidationSelection::Root(None),
    })
    .unwrap();
    assert_eq!(selected.profiles.len(), 1);
    assert_eq!(workspace.snapshot(), before);
    fs::remove_file(workspace.path("profiles/base.yaml")).unwrap();
    fs::remove_file(workspace.path("profiles/other.yaml")).unwrap();
    fs::rename(workspace.path("store"), workspace.path("unavailable-store")).unwrap();
    let before = workspace.snapshot();
    assert!(
        validate(&ValidationRequest {
            context: request.context,
            selection: ValidationSelection::All,
        })
        .is_err()
    );
    assert_eq!(workspace.snapshot(), before);
}

#[test]
fn queries_validate_without_target_or_state_access_and_plan_without_locking() {
    use crate::application::queries::*;
    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "source\n");
    let request = workspace.request(&[("a", "missing-parent/target")]);
    // A state path that cannot be used as a directory must be irrelevant to validation.
    workspace.write("state", "not a directory");
    let no_targets = crate::test_support::forbid_target_inspection();
    let _read_only = crate::test_support::forbid_mutation();
    let report = validate(&ValidationRequest {
        context: request.context.clone(),
        selection: ValidationSelection::All,
    })
    .unwrap();
    assert_eq!(report.profiles.len(), 1);
    assert!(report.profiles[0].1.is_ok());
    drop(no_targets);
    fs::remove_file(workspace.path("state")).unwrap();
    let report = plan_request(&request).unwrap();
    assert!(!report.plan.is_executable());
    assert!(!workspace.path("state").exists());
    assert!(!workspace.path("home/missing-parent").exists());
}

#[test]
fn diff_with_absent_state_needs_neither_home_nor_declarations() {
    let workspace = TestWorkspace::new();
    let home = ResolvedPath::new(workspace.path("absent-home")).unwrap();
    let report = crate::application::queries::diff(&home, &workspace.repository()).unwrap();
    assert!(report.resources.is_empty());
    assert!(report.active_operation.is_none());
    assert!(!workspace.path("state").exists());
}

#[test]
fn shared_coordination_keeps_both_entry_points_restricted_to_one_action() {
    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "source contents\n");
    let resources = ["first", "second"].map(|name| {
        ResolvedFileLink::new(
            FullyQualifiedResourceId::parse(&format!("base/{name}")).unwrap(),
            ResolvedPath::new(workspace.path("store/git/config")).unwrap(),
            ResolvedPath::new(workspace.path(&format!("home/{name}"))).unwrap(),
        )
        .unwrap()
    });
    for resources in [Vec::new(), resources.to_vec()] {
        let expected_kinds = vec![ActionKind::CreateLink; resources.len()];
        let resolved = ResolvedApplyInput::new_for_test(
            ResolvedDesired::new(ProfileId::parse("workstation").unwrap(), resources).unwrap(),
            BTreeMap::new(),
        );
        let coordinator = workspace.coordinator();
        assert!(matches!(
            coordinator.apply_create_link(&resolved, |_| panic!("unsupported plan")),
            Err(ApplyError::SliceFourRequiresSingleCreateAction { action_kinds })
                if action_kinds == expected_kinds
        ));
        assert!(matches!(
            coordinator.apply_stale_link(&resolved, |_| panic!("unsupported plan")),
            Err(ApplyError::SliceFiveRequiresSingleStaleAction { action_kinds })
                if action_kinds == expected_kinds
        ));
        assert!(!workspace.path("state/state.json").exists());
        assert_eq!(fs::read_dir(workspace.path("home")).unwrap().count(), 0);
        assert_eq!(
            fs::read_to_string(workspace.path("store/git/config")).unwrap(),
            "source contents\n"
        );
    }
}

#[cfg(unix)]
#[test]
fn stale_preflight_and_declined_confirmation_preserve_the_complete_state() {
    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "source contents\n");
    workspace
        .coordinator()
        .apply_create_link(&workspace.input(), |_| true)
        .unwrap();
    fs::remove_file(workspace.path("home/.gitconfig")).unwrap();
    let resolved = workspace.stale_input();
    let before = fs::read(workspace.path("state/state.json")).unwrap();

    // The create entry point must not start accepting stale actions through the shared path.
    assert!(matches!(
        workspace.coordinator().apply_create_link(&resolved, |_| panic!("wrong action kind")),
        Err(ApplyError::SliceFourRequiresSingleCreateAction { action_kinds })
            if action_kinds == [ActionKind::ForgetMissing]
    ));

    let mut coordinator = workspace.coordinator();
    coordinator.fail_next_state_write_preflight();
    assert!(matches!(
        coordinator.apply_stale_link(&resolved, |_| panic!("preflight must finish first")),
        Err(ApplyError::StatePreflight(_))
    ));
    assert_eq!(
        fs::read(workspace.path("state/state.json")).unwrap(),
        before
    );

    let result = workspace
        .coordinator()
        .apply_stale_link(&resolved, |plan| {
            assert_eq!(plan.actions()[0].kind(), ActionKind::ForgetMissing);
            assert_eq!(
                fs::read(workspace.path("state/state.json")).unwrap(),
                before
            );
            assert!(matches!(
                workspace.repository().acquire_exclusive(),
                Err(StateRepositoryError::LockContended { .. })
            ));
            false
        })
        .unwrap();
    assert!(matches!(result, StaleLinkApplyResult::Declined { .. }));
    assert_eq!(
        fs::read(workspace.path("state/state.json")).unwrap(),
        before
    );
    assert!(!workspace.path("home/.gitconfig").exists());
    assert_eq!(
        fs::read_to_string(workspace.path("store/git/config")).unwrap(),
        "source contents\n"
    );
}

#[cfg(unix)]
#[test]
fn ownership_handoff_rejects_an_unmanaged_target_without_recording_an_operation() {
    use std::os::unix::fs::symlink;

    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "owned source\n");
    workspace.write("store/git/other", "unmanaged source\n");
    workspace
        .coordinator()
        .apply_create_link(&workspace.input(), |_| true)
        .unwrap();
    let target = workspace.path("home/.gitconfig");
    fs::remove_file(&target).unwrap();
    let other = workspace.path("store/git/other");
    symlink(&other, &target).unwrap();
    let replacement = workspace.ownership_input("base/git-config-renamed", "git/config");

    let result = workspace
        .coordinator()
        .apply_replace_ownership(&replacement, |_| {
            panic!("an unmanaged target must not request confirmation")
        })
        .unwrap();

    assert!(matches!(
        result,
        ReplaceOwnershipApplyResult::Blocked { .. }
    ));
    assert_eq!(fs::read_link(&target).unwrap(), other);
    let state = workspace.repository().load().unwrap();
    assert!(state.active_operation().is_none());
    assert!(
        state
            .known()
            .get(&FullyQualifiedResourceId::parse("base/git-config").unwrap())
            .is_some()
    );
}

#[test]
fn blocked_plan_does_not_create_an_operation_record_or_replace_the_target() {
    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "[user]\nname = Example\n");
    workspace.write("home/.gitconfig", "user-owned contents\n");
    let resolved = workspace.input();

    let result = workspace
        .coordinator()
        .apply_create_link(&resolved, |_| {
            panic!("blocked plans must not request confirmation")
        })
        .unwrap();

    assert!(matches!(result, CreateLinkApplyResult::Blocked { .. }));
    assert_eq!(
        fs::read_to_string(workspace.path("home/.gitconfig")).unwrap(),
        "user-owned contents\n"
    );
    assert!(!workspace.path("state/state.json").exists());
}

#[test]
fn preflight_failure_leaves_target_and_operation_record_absent() {
    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "[user]\nname = Example\n");
    let resolved = workspace.input();
    fs::remove_file(workspace.path("store/git/config")).unwrap();
    fs::create_dir(workspace.path("store/git/config")).unwrap();

    let error = workspace
        .coordinator()
        .apply_create_link(&resolved, |_| {
            panic!("preflight failures must not request confirmation")
        })
        .unwrap_err();

    assert!(matches!(
        error,
        ApplyError::Preflight(CreateLinkExecutionError::SourceRecheck(
            crate::inspection::source::SourceVerificationError::SourceNotRegular { .. }
        ))
    ));
    assert!(!workspace.path("home/.gitconfig").exists());
    assert!(!workspace.path("state/state.json").exists());
    assert!(
        fs::metadata(workspace.path("store/git/config"))
            .unwrap()
            .is_dir()
    );
}

// Requires the supported Unix create path; Windows proves preflight rejection separately.
#[cfg(unix)]
#[test]
fn state_write_preflight_failure_skips_confirmation_and_leaves_no_operation_record() {
    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "[user]\nname = Example\n");
    let resolved = workspace.input();
    let mut coordinator = workspace.coordinator();
    coordinator.fail_next_state_write_preflight();

    let error = coordinator
        .apply_create_link(&resolved, |_| {
            panic!("state write preflight failures must not request confirmation")
        })
        .unwrap_err();

    assert!(matches!(
        error,
        ApplyError::StatePreflight(StateRepositoryError::StateWritePreflight { .. })
    ));
    assert!(!workspace.path("home/.gitconfig").exists());
    assert!(!workspace.path("state/state.json").exists());
    assert_eq!(
        fs::read_to_string(workspace.path("store/git/config")).unwrap(),
        "[user]\nname = Example\n"
    );
}

#[test]
fn capability_preflight_failure_skips_confirmation_and_leaves_no_operation_record() {
    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "[user]\nname = Example\n");
    let resolved = workspace.input();
    let mut coordinator = workspace.coordinator();
    coordinator.force_capability_failure_for_test();

    let error = coordinator
        .apply_create_link(&resolved, |_| {
            panic!("capability preflight failures must not request confirmation")
        })
        .unwrap_err();

    assert!(matches!(
        error,
        ApplyError::Preflight(CreateLinkExecutionError::PlatformCapability { .. })
    ));
    assert!(!workspace.path("home/.gitconfig").exists());
    assert!(!workspace.path("state/state.json").exists());
    assert_eq!(
        fs::read_to_string(workspace.path("store/git/config")).unwrap(),
        "[user]\nname = Example\n"
    );
}

#[cfg(windows)]
#[test]
fn windows_create_preflight_uses_the_retained_parent_capability() {
    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "[user]\nname = Example\n");
    let resolved = workspace.input();

    let result = workspace
        .coordinator()
        .apply_create_link(&resolved, |_| true)
        .unwrap();

    assert!(matches!(result, CreateLinkApplyResult::Applied { .. }));
    assert_eq!(
        fs::read_link(workspace.path("home/.gitconfig")).unwrap(),
        workspace.path("store/git/config")
    );
    assert!(
        workspace
            .repository()
            .load()
            .unwrap()
            .active_operation()
            .is_none()
    );
}

#[cfg(windows)]
#[test]
fn windows_create_rejects_a_source_parent_reparse_point_before_mutation() {
    use std::os::windows::fs::symlink_dir;

    use crate::test_support::{ExecutionBoundary, on_execution_boundary};

    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "source\n");
    let resolved = workspace.input();
    let source_parent = workspace.path("store/git");
    let outside = workspace.path("outside-source");
    let target = workspace.path("home/.gitconfig");
    let moved_source_parent = outside.clone();
    let _hook = on_execution_boundary(ExecutionBoundary::BeforeFinalRecheck, move || {
        fs::rename(&source_parent, &moved_source_parent)?;
        symlink_dir(&moved_source_parent, &source_parent)
    });

    let result = workspace
        .coordinator()
        .apply_create_link(&resolved, |_| true)
        .unwrap();

    assert!(matches!(result, CreateLinkApplyResult::Uncertain { .. }));
    assert!(fs::symlink_metadata(target).is_err());
    assert_eq!(
        fs::read_to_string(outside.join("config")).unwrap(),
        "source\n"
    );
    let state = workspace.repository().load().unwrap();
    assert!(state.known().resources().next().is_none());
    let (_, action) = state.active_operation().unwrap().actions().next().unwrap();
    assert_eq!(action.status(), ActionStatus::Uncertain);
}

// Requires the supported Unix create path; Windows proves preflight rejection separately.
#[cfg(unix)]
#[test]
fn declined_confirmation_follows_preflight_and_leaves_no_operation_record() {
    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "[user]\nname = Example\n");
    let resolved = workspace.input();

    let result = workspace
        .coordinator()
        .apply_create_link(&resolved, |plan| {
            assert!(plan.is_executable());
            assert_eq!(plan.actions().len(), 1);
            false
        })
        .unwrap();

    assert!(matches!(result, CreateLinkApplyResult::Declined { .. }));
    assert!(!workspace.path("home/.gitconfig").exists());
    assert!(!workspace.path("state/state.json").exists());
}

#[cfg(unix)]
#[test]
fn stale_unmanaged_replacement_blocks_without_changing_target_or_known_state() {
    use std::os::unix::fs::symlink;

    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "owned source\n");
    workspace.write("store/git/other", "unmanaged source\n");
    let current = workspace.input();
    workspace
        .coordinator()
        .apply_create_link(&current, |_| true)
        .unwrap();
    let target = workspace.path("home/.gitconfig");
    fs::remove_file(&target).unwrap();
    let other = workspace.path("store/git/other");
    symlink(&other, &target).unwrap();
    let stale = workspace.stale_input();

    let result = workspace
        .coordinator()
        .apply_stale_link(&stale, |_| {
            panic!("a blocked ownership conflict must not request confirmation")
        })
        .unwrap();

    assert!(matches!(result, StaleLinkApplyResult::Blocked { .. }));
    assert_eq!(fs::read_link(&target).unwrap(), other);
    assert_eq!(
        fs::read_to_string(workspace.path("store/git/config")).unwrap(),
        "owned source\n"
    );
    assert!(
        fs::symlink_metadata(workspace.path("home"))
            .unwrap()
            .is_dir()
    );
    assert!(
        workspace
            .repository()
            .load()
            .unwrap()
            .known()
            .get(&FullyQualifiedResourceId::parse("base/git-config").unwrap())
            .is_some()
    );
}

#[cfg(unix)]
#[test]
fn stale_unsafe_parent_blocks_without_touching_the_outside_target_or_known_state() {
    use std::os::unix::fs::symlink;

    let workspace = TestWorkspace::new();
    workspace.write("store/git/config", "owned source\n");
    let current = workspace.input();
    workspace
        .coordinator()
        .apply_create_link(&current, |_| true)
        .unwrap();
    fs::rename(workspace.path("home"), workspace.path("former-home")).unwrap();
    fs::create_dir(workspace.path("outside")).unwrap();
    workspace.write("outside/.gitconfig", "outside contents\n");
    symlink(workspace.path("outside"), workspace.path("home")).unwrap();
    let stale = workspace.stale_input();

    let result = workspace
        .coordinator()
        .apply_stale_link(&stale, |_| {
            panic!("an unsafe parent must not request confirmation")
        })
        .unwrap();

    assert!(matches!(result, StaleLinkApplyResult::Blocked { .. }));
    assert_eq!(
        fs::read_to_string(workspace.path("outside/.gitconfig")).unwrap(),
        "outside contents\n"
    );
    assert_eq!(
        fs::read_to_string(workspace.path("store/git/config")).unwrap(),
        "owned source\n"
    );
    assert!(
        workspace
            .repository()
            .load()
            .unwrap()
            .known()
            .get(&FullyQualifiedResourceId::parse("base/git-config").unwrap())
            .is_some()
    );
}
