//! Pure whole-tree transitions for Directory Copy.

use std::collections::{BTreeMap, BTreeSet};

use crate::domain::desired::ResolvedDesired;
use crate::domain::diagnostic::{Diagnostic, DirectoryCopyBlockReason};
use crate::domain::directory_copy::{
    DirectoryCopyAction, DirectoryCopyTarget, KnownDirectoryCopy, ResolvedDirectoryCopy,
};
use crate::domain::hashes::directory_copy_definition_hash;
use crate::domain::ids::FullyQualifiedResourceId;
use crate::domain::known::KnownState;
use crate::domain::paths::ResolvedPath;
use crate::domain::plan::{PlannedDirectoryCopyAction, PlannedResourceAction};
use crate::domain::task::KnownTask;

use super::PlanContribution;

pub(crate) fn identity_conflicts(
    desired: &ResolvedDesired,
    known: &KnownState,
    known_tasks: &[KnownTask],
    trees: &[ResolvedDirectoryCopy],
    known_trees: &[KnownDirectoryCopy],
) -> Vec<Diagnostic> {
    let current_non_tree = desired
        .variants()
        .iter()
        .map(|effect| effect.resource_id())
        .collect::<BTreeSet<_>>();
    let previous_tasks = known_tasks
        .iter()
        .map(|task| &task.resource_id)
        .collect::<BTreeSet<_>>();
    let previous_trees = known_trees
        .iter()
        .map(|tree| (&tree.resource_id, tree))
        .collect::<BTreeMap<_, _>>();
    let mut diagnostics = Vec::new();
    for tree in trees {
        let id = &tree.resource_id;
        let path = &tree.definition.target_path;
        let reason = if known.get_variant(id).is_some() || previous_tasks.contains(id) {
            Some(DirectoryCopyBlockReason::EffectHandoff)
        } else if previous_trees
            .get(id)
            .is_some_and(|old| &old.definition.target_path != path)
        {
            Some(DirectoryCopyBlockReason::Relocation)
        } else {
            None
        };
        if let Some(reason) = reason {
            diagnostics.push(blocked(id, path, reason));
        }
    }
    for tree in known_trees {
        if current_non_tree.contains(&tree.resource_id) {
            diagnostics.push(blocked(
                &tree.resource_id,
                &tree.definition.target_path,
                DirectoryCopyBlockReason::EffectHandoff,
            ));
        }
    }
    diagnostics
}

pub(super) fn contribute(
    desired: &[ResolvedDirectoryCopy],
    known: &[KnownDirectoryCopy],
    actual: &BTreeMap<ResolvedPath, DirectoryCopyTarget>,
) -> PlanContribution {
    let previous = known
        .iter()
        .map(|tree| (&tree.resource_id, tree))
        .collect::<BTreeMap<_, _>>();
    let current = desired
        .iter()
        .map(|tree| (&tree.resource_id, tree))
        .collect::<BTreeMap<_, _>>();
    let ids = current
        .keys()
        .chain(previous.keys())
        .copied()
        .collect::<BTreeSet<_>>();
    let mut actions = Vec::new();
    let mut diagnostics = Vec::new();
    for id in ids {
        let desired = current.get(id).copied();
        let known = previous.get(id).copied();
        let path = desired
            .map(|entry| &entry.definition.target_path)
            .or_else(|| known.map(|entry| &entry.definition.target_path))
            .expect("ID belongs to a Desired or Known tree");
        let Some(actual) = actual.get(path) else {
            diagnostics.push(Diagnostic::MissingActualObservation {
                target_path: path.clone(),
            });
            continue;
        };
        match select(desired, known, actual) {
            Ok(action) => actions.push(PlannedResourceAction::DirectoryCopy(Box::new(action))),
            Err(reason) => diagnostics.push(blocked(id, path, reason)),
        }
    }
    PlanContribution::new(actions, diagnostics)
}

fn select(
    desired: Option<&ResolvedDirectoryCopy>,
    known: Option<&KnownDirectoryCopy>,
    actual: &DirectoryCopyTarget,
) -> Result<PlannedDirectoryCopyAction, DirectoryCopyBlockReason> {
    use DirectoryCopyAction::{Create, ForgetMissing, Remove, Replace};
    use PlannedDirectoryCopyAction::{Mutation, Noop};

    let expected = matches!(actual, DirectoryCopyTarget::Complete(fingerprint)
        if known.is_some_and(|old| old.applied_tree.fingerprint() == fingerprint));
    match (desired, known, actual) {
        (Some(desired), known, DirectoryCopyTarget::Missing) => Ok(Mutation(Create {
            old: known.cloned(),
            final_effect: desired_effect(desired)?,
        })),
        (Some(desired), Some(old), _) if expected => {
            let unchanged = desired.definition == old.definition
                && desired.source_tree.fingerprint() == old.applied_tree.fingerprint();
            if unchanged {
                Ok(Noop(old.clone()))
            } else {
                Ok(Mutation(Replace {
                    old: old.clone(),
                    final_effect: desired_effect(desired)?,
                }))
            }
        }
        (None, Some(old), DirectoryCopyTarget::Missing) => Ok(Mutation(ForgetMissing(old.clone()))),
        (None, Some(old), _) if expected => Ok(Mutation(Remove(old.clone()))),
        (Some(desired), None, DirectoryCopyTarget::Complete(fingerprint))
            if desired.source_tree.fingerprint() == fingerprint =>
        {
            Err(DirectoryCopyBlockReason::MatchingUnmanaged(
                fingerprint.clone(),
            ))
        }
        _ => Err(DirectoryCopyBlockReason::UnexpectedTarget(actual.clone())),
    }
}

pub(super) fn desired_effect(
    desired: &ResolvedDirectoryCopy,
) -> Result<KnownDirectoryCopy, DirectoryCopyBlockReason> {
    Ok(KnownDirectoryCopy {
        resource_id: desired.resource_id.clone(),
        definition_hash: directory_copy_definition_hash(&desired.definition)
            .map_err(|_| DirectoryCopyBlockReason::InvalidDefinition)?,
        definition: desired.definition.clone(),
        applied_tree: desired.source_tree.clone(),
    })
}

fn blocked(
    id: &FullyQualifiedResourceId,
    path: &ResolvedPath,
    reason: DirectoryCopyBlockReason,
) -> Diagnostic {
    Diagnostic::DirectoryCopyBlocked {
        resource_id: id.clone(),
        target_path: path.clone(),
        reason,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::desired::{
        ResolvedOrchestration, ResolvedResource, ResolvedResourceOrchestration,
    };
    use crate::domain::directory_copy::{
        DirectoryCopyDefinition, TreeEntry, TreeEntryKind, TreeManifest,
    };
    use crate::domain::file_copy::ContentFingerprint;
    use crate::domain::file_link::ResolvedFileLink;
    use crate::domain::ids::ProfileId;
    use crate::domain::known::{AppliedDirectEdge, AppliedLifecycleTopology, KnownFileLink};
    use crate::domain::plan::{ActionKind, ActionReason};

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

    fn tree() -> ResolvedDirectoryCopy {
        ResolvedDirectoryCopy {
            resource_id: id("tree"),
            definition: DirectoryCopyDefinition::new(path("historical-store/tree"), path("target"))
                .unwrap(),
            source_tree: TreeManifest::from_observed_entries(vec![TreeEntry {
                path: vec![],
                kind: TreeEntryKind::Directory,
            }])
            .unwrap(),
        }
    }

    fn changed_content() -> TreeManifest {
        TreeManifest::from_observed_entries(vec![
            TreeEntry {
                path: vec![],
                kind: TreeEntryKind::Directory,
            },
            TreeEntry {
                path: vec!["new".into()],
                kind: TreeEntryKind::File(
                    ContentFingerprint::parse(format!("sha256:{}", "a".repeat(64))).unwrap(),
                ),
            },
        ])
        .unwrap()
    }

    #[test]
    fn directory_copy_selects_every_lifecycle_row() {
        use DirectoryCopyTarget::*;
        use PlannedDirectoryCopyAction::{Mutation, Noop};
        let desired = tree();
        let old = desired_effect(&desired).unwrap();
        let expected = Complete(old.applied_tree.fingerprint().clone());
        let drifted = Complete(changed_content().fingerprint().clone());

        assert!(matches!(
            select(Some(&desired), None, &Missing).unwrap(),
            Mutation(DirectoryCopyAction::Create { old: None, .. })
        ));
        assert!(
            matches!(select(Some(&desired), Some(&old), &Missing).unwrap(),
            Mutation(DirectoryCopyAction::Create { old: Some(previous), .. }) if previous == old)
        );
        assert_eq!(
            select(Some(&desired), Some(&old), &expected),
            Ok(Noop(old.clone()))
        );
        assert_eq!(
            select(None, Some(&old), &expected),
            Ok(Mutation(DirectoryCopyAction::Remove(old.clone())))
        );
        assert_eq!(
            select(None, Some(&old), &Missing),
            Ok(Mutation(DirectoryCopyAction::ForgetMissing(old.clone())))
        );
        assert_eq!(
            select(Some(&desired), None, &expected),
            Err(DirectoryCopyBlockReason::MatchingUnmanaged(
                old.applied_tree.fingerprint().clone()
            ))
        );

        let failing_path = desired.definition.target_path.as_path().to_owned();
        for actual in [
            &drifted,
            &NonDirectory,
            &Unsafe {
                path: failing_path.clone(),
            },
            &Unavailable { path: failing_path },
        ] {
            for (desired, previous) in [
                (Some(&desired), None),
                (Some(&desired), Some(&old)),
                (None, Some(&old)),
            ] {
                assert_eq!(
                    select(desired, previous, actual),
                    Err(DirectoryCopyBlockReason::UnexpectedTarget(actual.clone()))
                );
            }
        }

        let mut source_path_only = desired.clone();
        source_path_only.definition.source_path = path("another-store/tree");
        let changed = ResolvedDirectoryCopy {
            source_tree: changed_content(),
            ..desired
        };
        for desired in [&source_path_only, &changed] {
            let replaced = select(Some(desired), Some(&old), &expected).unwrap();
            let replaced = PlannedResourceAction::DirectoryCopy(Box::new(replaced));
            assert_eq!(replaced.kind(), ActionKind::ReplaceDirectoryCopy);
            assert_eq!(replaced.reason(), ActionReason::SourceChanged);
        }
        // New Source bytes matching a drifted Target do not restore ownership proof.
        assert_eq!(
            select(Some(&changed), Some(&old), &drifted),
            Err(DirectoryCopyBlockReason::UnexpectedTarget(drifted))
        );
    }

    fn link(name: &str) -> ResolvedFileLink {
        ResolvedFileLink::new(id(name), path("store/link"), path("other-target")).unwrap()
    }

    fn desired(
        effects: Vec<ResolvedResource>,
        facts: Vec<ResolvedResourceOrchestration>,
    ) -> ResolvedDesired {
        ResolvedDesired::new(ProfileId::parse("base").unwrap(), effects)
            .unwrap()
            .with_orchestration(ResolvedOrchestration::new(vec![], facts))
    }

    #[test]
    fn directory_copy_blocks_relocation_and_effect_handoffs_before_classification() {
        let wanted = tree();
        let old = desired_effect(&wanted).unwrap();
        let changed = ResolvedDirectoryCopy {
            definition: DirectoryCopyDefinition::new(path("source"), path("new-target")).unwrap(),
            ..wanted.clone()
        };
        let no_desired = desired(vec![], vec![]);
        let none_known = KnownState::default();
        let diagnostics = identity_conflicts(
            &no_desired,
            &none_known,
            &[],
            &[changed],
            std::slice::from_ref(&old),
        );
        assert!(matches!(
            &diagnostics[..],
            [Diagnostic::DirectoryCopyBlocked {
                reason: DirectoryCopyBlockReason::Relocation,
                ..
            }]
        ));

        let link = link("tree");
        let other = desired(vec![link.clone().into()], vec![]);
        let link_known = KnownState::new([KnownFileLink::from_resolved(&link)]).unwrap();
        for diagnostics in [
            identity_conflicts(&no_desired, &link_known, &[], &[wanted], &[]),
            identity_conflicts(&other, &none_known, &[], &[], &[old]),
        ] {
            assert!(matches!(
                &diagnostics[..],
                [Diagnostic::DirectoryCopyBlocked {
                    reason: DirectoryCopyBlockReason::EffectHandoff,
                    ..
                }]
            ));
        }
    }

    #[test]
    fn directory_copy_shares_current_and_stale_ordering_with_file_links() {
        let tree = tree();
        let old_tree = desired_effect(&tree).unwrap();
        let link = link("aaa");
        let link_create = PlannedResourceAction::from(
            crate::domain::plan::PlannedAction::create_link(link.clone()),
        );
        let desired = desired(
            vec![link.clone().into()],
            vec![
                ResolvedResourceOrchestration::new(
                    link.resource_id().clone(),
                    None,
                    vec![tree.resource_id.clone()],
                ),
                ResolvedResourceOrchestration::new(tree.resource_id.clone(), None, vec![]),
            ],
        );
        let tree_contribution = contribute(
            std::slice::from_ref(&tree),
            &[],
            &BTreeMap::from([(
                tree.definition.target_path.clone(),
                DirectoryCopyTarget::Missing,
            )]),
        );
        let mut actions = tree_contribution.resource_actions;
        actions.push(link_create.clone());
        let graph = super::super::action_graph::schedule_with_known_ids(
            &desired,
            &KnownState::default(),
            [],
            &actions,
        );
        assert!(graph.diagnostics().is_empty());
        assert_eq!(graph.plan_graph().schedule, ["base/tree", "base/aaa"]);
        assert_eq!(graph.plan_graph().actions.len(), 2);

        let graph = super::super::action_graph::schedule_with_known_ids(
            &desired,
            &KnownState::default(),
            [&old_tree.resource_id],
            &[link_create],
        );
        assert!(graph.diagnostics().is_empty());
        assert_eq!(graph.plan_graph().schedule, ["base/aaa"]);

        let old_link = KnownFileLink::from_resolved(&link);
        let known = KnownState::new([old_link.clone()]).unwrap().with_topology(
            AppliedLifecycleTopology::new(
                vec![AppliedDirectEdge {
                    from: old_tree.resource_id.clone(),
                    to: link.resource_id().clone(),
                    origin: "depends_on",
                }],
                vec![],
                vec![],
                vec![],
            ),
        );
        let actions = [
            PlannedResourceAction::DirectoryCopy(Box::new(PlannedDirectoryCopyAction::Mutation(
                DirectoryCopyAction::Remove(old_tree.clone()),
            ))),
            crate::domain::plan::PlannedAction::remove_link(old_link).into(),
        ];
        let empty = ResolvedDesired::new(
            ProfileId::parse("base").unwrap(),
            Vec::<ResolvedResource>::new(),
        )
        .unwrap();
        let graph = super::super::action_graph::schedule_with_known_ids(
            &empty,
            &known,
            [&old_tree.resource_id],
            &actions,
        );
        assert!(graph.diagnostics().is_empty());
        assert_eq!(graph.plan_graph().schedule, ["base/aaa", "base/tree"]);
    }
}
