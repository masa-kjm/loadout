use super::*;

use crate::domain::actual::{ActualFileCopy, ActualFileLink, ParentSafety};
use crate::domain::desired::{ResolvedOrchestration, ResolvedResourceOrchestration, ResolvedStage};
use crate::domain::directory_copy::{
    DirectoryCopyDefinition, TreeEntry, TreeEntryKind, TreeManifest,
};
use crate::domain::directory_link::{ActualDirectoryLink, ResolvedDirectoryLink};
use crate::domain::file_copy::{ContentFingerprint, ResolvedFileCopy};
use crate::domain::file_link::ResolvedFileLink;
use crate::domain::ids::ProfileId;
use crate::domain::known::{AppliedBarrier, AppliedDirectEdge};
use crate::domain::task::{TaskApply, TaskInspectionError, TaskProcess, TaskStdin};

fn path(name: &str) -> ResolvedPath {
    let root = if cfg!(windows) {
        "C:\\fixture"
    } else {
        "/fixture"
    };
    ResolvedPath::new(std::path::Path::new(root).join(name)).unwrap()
}

fn id(name: &str) -> FullyQualifiedResourceId {
    FullyQualifiedResourceId::parse(&format!("base/{name}")).unwrap()
}

fn fingerprint(digit: &str) -> ContentFingerprint {
    ContentFingerprint::parse(format!("sha256:{}", digit.repeat(64))).unwrap()
}

fn link(name: &str) -> ResolvedFileLink {
    ResolvedFileLink::new(id(name), path(&format!("store/{name}")), path(name)).unwrap()
}

fn desired(resources: impl IntoIterator<Item = ResolvedResource>) -> ResolvedDesired {
    ResolvedDesired::new(ProfileId::parse("base").unwrap(), resources).unwrap()
}

fn execution(arguments: Vec<TaskArgument>) -> TaskExecution {
    TaskExecution {
        run: TaskRun::Process(TaskProcess {
            executable: "fixture".into(),
            arguments,
        }),
        working_directory: ".".into(),
        inherit_env: vec![],
        stdin: TaskStdin::Closed,
        timeout_seconds: None,
    }
}

fn task(name: &str, effect_key: Option<&str>) -> ResolvedTask {
    ResolvedTask::new(
        id(name),
        effect_key.map(str::to_owned),
        execution(vec![]),
        TaskApply {
            execution: execution(vec![]),
            capture: None,
        },
        TaskRemoval::Persistent,
    )
}

fn known_task(task: &ResolvedTask) -> KnownTask {
    KnownTask {
        resource_id: task.resource_id().clone(),
        definition_hash: task_definition_hash(task),
        effect_key: task.effect_key().map(str::to_owned),
        observe: task.observe().clone(),
        removal: task.removal().clone(),
    }
}

fn tree(with_child: bool) -> TreeManifest {
    let mut entries = vec![TreeEntry {
        path: vec![],
        kind: TreeEntryKind::Directory,
    }];
    if with_child {
        entries.push(TreeEntry {
            path: vec!["child".into()],
            kind: TreeEntryKind::Directory,
        });
    }
    TreeManifest::from_observed_entries(entries).unwrap()
}

fn stage(name: &str) -> String {
    format!("stage/base/{name}")
}

#[derive(Default)]
struct Observations {
    files: ActualState,
    directory_links: ActualDirectoryLinkState,
    trees: BTreeMap<ResolvedPath, DirectoryCopyTarget>,
    tasks: TaskActualState,
    disjoint: BTreeSet<FullyQualifiedResourceId>,
}

impl Observations {
    fn views(&self) -> AdoptionObservations<'_> {
        AdoptionObservations {
            files: &self.files,
            directory_links: &self.directory_links,
            trees: &self.trees,
            tasks: &self.tasks,
            disjoint: &self.disjoint,
        }
    }
}

#[test]
fn exact_file_effects_publish_together_and_each_failed_proof_rejects_the_entire_batch() {
    let file = link("link");
    let copy = ResolvedFileCopy::new(
        id("copy"),
        path("store/copy"),
        path("copy"),
        fingerprint("1"),
    )
    .unwrap();
    let directory =
        ResolvedDirectoryLink::new(id("directory"), path("store/directory"), path("directory"))
            .unwrap();
    let copied_tree = ResolvedDirectoryCopy {
        resource_id: id("tree"),
        definition: DirectoryCopyDefinition::new(path("store/tree"), path("tree")).unwrap(),
        source_tree: tree(true),
    };
    let desired = desired([
        file.clone().into(),
        copy.clone().into(),
        directory.clone().into(),
    ]);
    let ids = [id("tree"), id("directory"), id("link"), id("copy")];
    let prepare_batch = |ids| {
        prepare(
            ids,
            &desired,
            std::slice::from_ref(&copied_tree),
            &KnownState::empty(),
            &[],
            &[],
        )
        .unwrap()
    };
    let example = |file_observation, copy_observation, directory_observation, tree_observation| {
        Observations {
            files: ActualState::new([
                ActualResource::from(ActualFileLink::new(path("link"), file_observation).unwrap()),
                ActualResource::from(ActualFileCopy::new(path("copy"), copy_observation).unwrap()),
            ])
            .unwrap(),
            directory_links: ActualDirectoryLinkState::new([ActualDirectoryLink::new(
                path("directory"),
                directory_observation,
            )
            .unwrap()])
            .unwrap(),
            trees: BTreeMap::from([(path("tree"), tree_observation)]),
            disjoint: ids.iter().cloned().collect(),
            ..Default::default()
        }
    };
    let good_file = TargetObservation::MatchingUnmanagedLink {
        link_target: file.link_target().clone(),
    };
    let good_copy = CopyTargetObservation::OtherRegularFile {
        content_fingerprint: fingerprint("1"),
    };
    let good_dir = TargetObservation::MatchingUnmanagedLink {
        link_target: directory.link_target().clone(),
    };
    let good_tree = DirectoryCopyTarget::Complete(copied_tree.source_tree.fingerprint().clone());
    let exact = || {
        example(
            good_file.clone(),
            good_copy.clone(),
            good_dir.clone(),
            good_tree.clone(),
        )
    };
    let proposal = prepare_batch(&ids).propose(exact().views()).unwrap();
    let mut permuted = ids.clone();
    permuted.reverse();
    assert_eq!(
        prepare_batch(&permuted).propose(exact().views()).unwrap(),
        proposal
    );
    assert_eq!(
        proposal
            .additions()
            .iter()
            .map(AdoptionEffect::resource_id)
            .cloned()
            .collect::<Vec<_>>(),
        [id("copy"), id("directory"), id("link"), id("tree")]
    );
    assert!(matches!(proposal.additions().last(),
        Some(AdoptionEffect::DirectoryCopy(effect)) if effect.applied_tree == copied_tree.source_tree));

    for actual in [
        example(
            TargetObservation::Missing,
            good_copy.clone(),
            good_dir.clone(),
            good_tree.clone(),
        ),
        example(
            good_file.clone(),
            CopyTargetObservation::OtherRegularFile {
                content_fingerprint: fingerprint("2"),
            },
            good_dir.clone(),
            good_tree.clone(),
        ),
        example(
            good_file.clone(),
            good_copy.clone(),
            TargetObservation::UnsafePath {
                parent_safety: ParentSafety::Symlink,
            },
            good_tree.clone(),
        ),
        example(
            good_file.clone(),
            good_copy.clone(),
            good_dir.clone(),
            DirectoryCopyTarget::Complete(tree(false).fingerprint().clone()),
        ),
    ] {
        assert!(prepare_batch(&ids).propose(actual.views()).is_err());
    }
    let mut unavailable = exact();
    unavailable.trees.clear();
    assert!(prepare_batch(&ids).propose(unavailable.views()).is_err());
    let mut unsafe_claim = exact();
    unsafe_claim.disjoint.remove(&id("link"));
    assert!(prepare_batch(&ids).propose(unsafe_claim.views()).is_err());
}

#[test]
fn task_selection_rejects_missing_permissions_evidence_capture_and_global_key_conflicts() {
    let job = task("job", Some("claim"));
    let known = KnownState::empty();
    let single = desired([job.clone().into()]);
    let batch = [id("job")];
    let prepare_batch = || prepare(&batch, &single, &[], &known, &[], &[]).unwrap();
    for observed in [
        TaskActual::Unsatisfied,
        TaskActual::Unobserved,
        TaskActual::InspectionError(TaskInspectionError::CommandError),
    ] {
        let mut actual = Observations::default();
        actual
            .tasks
            .insert(id("job"), TaskObservationSource::Desired, observed)
            .unwrap();
        assert!(prepare_batch().propose(actual.views()).is_err());
    }
    let mut satisfied = Observations::default();
    satisfied
        .tasks
        .insert(
            id("job"),
            TaskObservationSource::Desired,
            TaskActual::Satisfied,
        )
        .unwrap();
    assert_eq!(
        prepare_batch()
            .propose(satisfied.views())
            .unwrap()
            .additions(),
        &[AdoptionEffect::Task(id("job"))]
    );

    let conflicting = desired([job.clone().into(), task("unselected", Some("claim")).into()]);
    assert!(prepare(&batch, &conflicting, &[], &known, &[], &[]).is_err());
    assert!(
        prepare(
            &batch,
            &single,
            &[],
            &known,
            &[known_task(&task("stale", Some("claim")))],
            &[]
        )
        .is_err()
    );
    for invalid in [
        vec![],
        vec![id("job"), id("job")],
        vec![id("job"), id("unknown")],
    ] {
        assert!(prepare(&invalid, &single, &[], &known, &[], &[]).is_err());
    }
    assert!(prepare(&batch, &single, &[], &known, &[known_task(&job)], &[]).is_err());

    let captured = ResolvedTask::new(
        id("job"),
        None,
        execution(vec![]),
        TaskApply {
            execution: execution(vec![]),
            capture: Some(BTreeMap::new()),
        },
        TaskRemoval::Persistent,
    );
    let needs_data = ResolvedTask::new(
        id("job"),
        None,
        execution(vec![]),
        TaskApply {
            execution: execution(vec![]),
            capture: None,
        },
        TaskRemoval::Remove {
            execution: Box::new(execution(vec![TaskArgument::ManagedData {
                managed_data: "token".into(),
            }])),
        },
    );
    for task in [captured, needs_data] {
        assert!(prepare(&batch, &desired([task.into()]), &[], &known, &[], &[]).is_err());
    }
}

fn barrier(name: &str, after: &[&str], members: &[&str]) -> AppliedBarrier {
    AppliedBarrier {
        id: stage(name),
        after: after.iter().map(|name| stage(name)).collect(),
        members: members.iter().map(|name| id(name)).collect(),
        origin: "stage",
    }
}

#[test]
fn adoption_proves_effective_and_transitive_recorded_predecessors_using_old_task_observe() {
    let early = task("early", None);
    let middle = task("middle", None);
    let same_stage = task("same-stage", None);
    let direct = task("direct", None);
    let outside = task("outside", None);
    let z = task("z-first", None);
    let a = task("a-last", None);
    let known_tasks = [&early, &middle, &same_stage, &direct, &outside].map(known_task);
    let recorded = vec![
        barrier("earlier", &[], &["early"]),
        barrier("later", &["middle"], &["same-stage"]),
        barrier("middle", &["earlier"], &["middle"]),
        barrier("untouched", &[], &["outside"]),
    ];
    let base = AppliedLifecycleTopology::try_new(vec![], vec![], vec![], recorded.clone()).unwrap();
    let known = KnownState::empty().with_topology(base);
    let orchestration = ResolvedOrchestration::new(
        vec![
            ResolvedStage::new(stage("later"), vec![stage("gap")]),
            ResolvedStage::new(stage("gap"), vec![stage("start")]),
            ResolvedStage::new(stage("start"), vec![]),
        ],
        vec![
            ResolvedResourceOrchestration::new(id("z-first"), Some(stage("start")), vec![]),
            ResolvedResourceOrchestration::new(
                id("a-last"),
                Some(stage("later")),
                vec![id("direct")],
            ),
            ResolvedResourceOrchestration::new(id("direct"), None, vec![]),
            ResolvedResourceOrchestration::new(id("early"), None, vec![]),
            ResolvedResourceOrchestration::new(id("middle"), None, vec![]),
            ResolvedResourceOrchestration::new(id("outside"), None, vec![]),
            ResolvedResourceOrchestration::new(id("same-stage"), None, vec![]),
        ],
    );
    let resources = [
        early.clone(),
        middle.clone(),
        same_stage,
        direct,
        outside,
        z,
        a,
    ];
    let all =
        || desired(resources.clone().map(Into::into)).with_orchestration(orchestration.clone());
    let batch = [id("a-last"), id("z-first")];
    let prepare_batch = || prepare(&batch, &all(), &[], &known, &known_tasks, &[]).unwrap();
    let requirements = prepare_batch();
    assert_eq!(
        requirements.prerequisites,
        BTreeSet::from([id("direct"), id("early"), id("middle")])
    );
    let evidence = |missing: Option<FullyQualifiedResourceId>, source| {
        let mut evidence = Observations::default();
        for name in ["direct", "early", "middle"] {
            let id = id(name);
            let role = if missing.as_ref() == Some(&id) {
                source
            } else {
                TaskObservationSource::Old
            };
            evidence
                .tasks
                .insert(id, role, TaskActual::Satisfied)
                .unwrap();
        }
        for id in &batch {
            evidence
                .tasks
                .insert(
                    id.clone(),
                    TaskObservationSource::Desired,
                    TaskActual::Satisfied,
                )
                .unwrap();
        }
        evidence
    };
    let proposal = requirements
        .propose(evidence(None, TaskObservationSource::Old).views())
        .unwrap();
    assert_eq!(
        proposal
            .additions()
            .iter()
            .map(AdoptionEffect::resource_id)
            .cloned()
            .collect::<Vec<_>>(),
        [id("z-first"), id("a-last")]
    );
    assert_eq!(
        proposal.topology().current_direct(),
        &[AppliedDirectEdge {
            from: id("direct"),
            to: id("a-last"),
            origin: "depends_on"
        }]
    );
    assert_eq!(
        proposal.topology().current_barriers(),
        &[barrier("start", &[], &["z-first"])]
    );
    let mut advanced = recorded;
    advanced[1] = barrier("later", &["middle", "start"], &["a-last", "same-stage"]);
    assert_eq!(proposal.topology().historical_barriers(), advanced);
    for missing in ["direct", "early", "middle"] {
        assert!(
            prepare_batch()
                .propose(evidence(Some(id(missing)), TaskObservationSource::Desired).views())
                .is_err()
        );
    }

    let edited = resources.clone().map(|resource| {
        if resource.resource_id() == &id("early") {
            task("early", Some("changed"))
        } else {
            resource
        }
    });
    let changed = desired(edited.map(Into::into)).with_orchestration(orchestration.clone());
    assert!(prepare(&batch, &changed, &[], &known, &known_tasks, &[]).is_err());
    let stale = desired(
        resources
            .into_iter()
            .filter(|resource| resource.resource_id() != &id("middle"))
            .map(Into::into),
    )
    .with_orchestration(orchestration);
    assert!(prepare(&batch, &stale, &[], &known, &known_tasks, &[]).is_err());
}

#[test]
fn unchanged_declared_predecessor_requires_evidence_without_backfilling_membership() {
    let first = link("first");
    let adopted = link("adopted");
    let desired = desired([first.clone().into(), adopted.clone().into()]).with_orchestration(
        ResolvedOrchestration::new(
            vec![
                ResolvedStage::new(stage("early"), vec![]),
                ResolvedStage::new(stage("later"), vec![stage("early")]),
            ],
            vec![
                ResolvedResourceOrchestration::new(id("first"), Some(stage("early")), vec![]),
                ResolvedResourceOrchestration::new(id("adopted"), Some(stage("later")), vec![]),
            ],
        ),
    );
    let known = KnownState::new([KnownFileLink::from_resolved(&first)]).unwrap();
    let prepare_batch = || prepare(&[id("adopted")], &desired, &[], &known, &[], &[]).unwrap();
    assert!(
        prepare(
            &[id("adopted")],
            &desired,
            &[],
            &KnownState::empty(),
            &[],
            &[]
        )
        .is_err()
    );
    let observations = |known_observation| Observations {
        files: ActualState::new([
            ActualFileLink::new(first.target_path().clone(), known_observation).unwrap(),
            ActualFileLink::new(
                adopted.target_path().clone(),
                TargetObservation::MatchingUnmanagedLink {
                    link_target: adopted.link_target().clone(),
                },
            )
            .unwrap(),
        ])
        .unwrap(),
        disjoint: BTreeSet::from([id("first"), id("adopted")]),
        ..Default::default()
    };
    assert!(
        prepare_batch()
            .propose(observations(TargetObservation::Missing).views())
            .is_err()
    );
    let proposal = prepare_batch()
        .propose(
            observations(TargetObservation::ExpectedLink {
                link_target: first.link_target().clone(),
            })
            .views(),
        )
        .unwrap();
    assert_eq!(
        proposal.topology().current_barriers(),
        &[barrier("later", &[], &["adopted"])]
    );
}

#[test]
fn inherited_phase_orders_new_members_of_its_recorded_predecessors() {
    let old = task("old", None);
    let old_end = task("old-end", None);
    let desired = desired(
        [
            old.clone(),
            old_end.clone(),
            task("a-last", None),
            task("z-first", None),
        ]
        .map(Into::into),
    )
    .with_orchestration(ResolvedOrchestration::new(
        vec![
            ResolvedStage::new(stage("first"), vec![]),
            ResolvedStage::new(stage("last"), vec![]),
        ],
        vec![
            ResolvedResourceOrchestration::new(id("a-last"), Some(stage("last")), vec![]),
            ResolvedResourceOrchestration::new(id("z-first"), Some(stage("first")), vec![]),
            ResolvedResourceOrchestration::new(id("old"), None, vec![]),
            ResolvedResourceOrchestration::new(id("old-end"), None, vec![]),
        ],
    ));
    let known = KnownState::empty().with_topology(AppliedLifecycleTopology::new(
        vec![],
        vec![],
        vec![
            barrier("first", &[], &["old"]),
            barrier("last", &["first"], &["old-end"]),
        ],
        vec![],
    ));
    let requirements = prepare(
        &[id("a-last"), id("z-first")],
        &desired,
        &[],
        &known,
        &[known_task(&old), known_task(&old_end)],
        &[],
    )
    .unwrap();
    assert_eq!(requirements.prerequisites, BTreeSet::from([id("old")]));
    let mut actual = Observations::default();
    for (name, source) in [
        ("a-last", TaskObservationSource::Desired),
        ("z-first", TaskObservationSource::Desired),
        ("old", TaskObservationSource::Old),
    ] {
        actual
            .tasks
            .insert(id(name), source, TaskActual::Satisfied)
            .unwrap();
    }
    let proposal = requirements.propose(actual.views()).unwrap();
    assert_eq!(
        proposal
            .additions()
            .iter()
            .map(AdoptionEffect::resource_id)
            .cloned()
            .collect::<Vec<_>>(),
        [id("z-first"), id("a-last")],
    );
}

#[test]
fn new_phase_relation_orders_members_of_transitively_recorded_predecessors() {
    let old_first = task("old-first", None);
    let old_middle = task("old-middle", None);
    let desired = desired(
        [
            old_first.clone(),
            old_middle.clone(),
            task("a-last", None),
            task("z-first", None),
        ]
        .map(Into::into),
    )
    .with_orchestration(ResolvedOrchestration::new(
        vec![
            ResolvedStage::new(stage("first"), vec![]),
            ResolvedStage::new(stage("middle"), vec![]),
            ResolvedStage::new(stage("last"), vec![stage("middle")]),
        ],
        vec![
            ResolvedResourceOrchestration::new(id("a-last"), Some(stage("last")), vec![]),
            ResolvedResourceOrchestration::new(id("z-first"), Some(stage("first")), vec![]),
            ResolvedResourceOrchestration::new(id("old-first"), None, vec![]),
            ResolvedResourceOrchestration::new(id("old-middle"), None, vec![]),
        ],
    ));
    let known = KnownState::empty().with_topology(AppliedLifecycleTopology::new(
        vec![],
        vec![],
        vec![
            barrier("first", &[], &["old-first"]),
            barrier("middle", &["first"], &["old-middle"]),
        ],
        vec![],
    ));
    let requirements = prepare(
        &[id("a-last"), id("z-first")],
        &desired,
        &[],
        &known,
        &[known_task(&old_first), known_task(&old_middle)],
        &[],
    )
    .unwrap();
    assert_eq!(
        requirements.prerequisites,
        BTreeSet::from([id("old-first"), id("old-middle")])
    );
    let mut evidence = Observations::default();
    for id in &requirements.selected {
        evidence
            .tasks
            .insert(
                id.clone(),
                TaskObservationSource::Desired,
                TaskActual::Satisfied,
            )
            .unwrap();
    }
    for id in &requirements.prerequisites {
        evidence
            .tasks
            .insert(
                id.clone(),
                TaskObservationSource::Old,
                TaskActual::Satisfied,
            )
            .unwrap();
    }
    let proposal = requirements.propose(evidence.views()).unwrap();
    assert_eq!(
        proposal
            .additions()
            .iter()
            .map(AdoptionEffect::resource_id)
            .cloned()
            .collect::<Vec<_>>(),
        [id("z-first"), id("a-last")]
    );
    assert_eq!(
        proposal.topology().current_barriers(),
        &[
            barrier("first", &[], &["old-first", "z-first"]),
            barrier("last", &["middle"], &["a-last"]),
            barrier("middle", &["first"], &["old-middle"])
        ]
    );
}

#[test]
fn rejects_declared_cycles_missing_endpoints_and_recorded_order_conflicts() {
    let desired = desired([link("a").into(), link("b").into(), link("new").into()]);
    let ordering = |a_dependencies, b_dependencies, new_dependencies| {
        ResolvedOrchestration::new(
            vec![],
            vec![
                ResolvedResourceOrchestration::new(id("a"), None, a_dependencies),
                ResolvedResourceOrchestration::new(id("b"), None, b_dependencies),
                ResolvedResourceOrchestration::new(id("new"), None, new_dependencies),
            ],
        )
    };
    let empty = KnownState::empty();
    for facts in [
        ordering(vec![id("b")], vec![id("a")], vec![]),
        ordering(vec![id("absent")], vec![], vec![]),
    ] {
        assert!(
            prepare(
                &[id("a"), id("b")],
                &desired.clone().with_orchestration(facts),
                &[],
                &empty,
                &[],
                &[]
            )
            .is_err()
        );
    }
    let recorded = AppliedLifecycleTopology::try_new(
        vec![AppliedDirectEdge {
            from: id("a"),
            to: id("b"),
            origin: "depends_on",
        }],
        vec![],
        vec![],
        vec![],
    )
    .unwrap();
    let known = KnownState::new([
        KnownFileLink::from_resolved(&link("a")),
        KnownFileLink::from_resolved(&link("b")),
    ])
    .unwrap()
    .with_topology(recorded);
    assert!(
        prepare(
            &[id("new")],
            &desired.with_orchestration(ordering(vec![id("b")], vec![], vec![id("a")])),
            &[],
            &known,
            &[],
            &[]
        )
        .is_err()
    );
}

#[test]
fn final_topology_rejects_combined_cycles_and_unknown_applied_endpoints() {
    let desired = desired([link("new").into()]);
    let known = KnownState::new([
        KnownFileLink::from_resolved(&link("a")),
        KnownFileLink::from_resolved(&link("b")),
    ])
    .unwrap();
    let barriers = vec![
        barrier("early", &[], &["a"]),
        barrier("late", &["early"], &["b"]),
    ];
    for to in ["a", "unknown"] {
        let topology = AppliedLifecycleTopology::try_new(
            vec![AppliedDirectEdge {
                from: id("b"),
                to: id(to),
                origin: "depends_on",
            }],
            vec![],
            barriers.clone(),
            vec![],
        )
        .unwrap();
        assert!(
            prepare(
                &[id("new")],
                &desired,
                &[],
                &known.clone().with_topology(topology),
                &[],
                &[],
            )
            .is_err()
        );
    }
}
