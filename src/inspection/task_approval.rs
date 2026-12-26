//! One-invocation observation permissions shared by Desired, Known, and active actions.

use std::collections::BTreeSet;

use crate::declaration::runtime_config::TaskObserveApproval;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ApprovalChoice {
    Deny,
    Once,
    Always,
}

#[derive(Clone, Debug)]
pub(crate) struct ApprovalSet {
    saved: BTreeSet<TaskObserveApproval>,
    invocation: BTreeSet<TaskObserveApproval>,
}

impl ApprovalSet {
    pub(crate) fn new(saved: &[TaskObserveApproval]) -> Self {
        Self {
            saved: saved.iter().cloned().collect(),
            invocation: BTreeSet::new(),
        }
    }

    /// Retain invocation grants and revalidate previously accepted saved entries.
    pub(crate) fn recheck_saved(&self, saved: &[TaskObserveApproval]) -> Self {
        let mut current = self.clone();
        current.saved.retain(|approval| saved.contains(approval));
        current
    }

    pub(crate) fn is_allowed(&self, approval: &TaskObserveApproval) -> bool {
        self.saved.contains(approval) || self.invocation.contains(approval)
    }

    pub(crate) fn is_saved(&self, approval: &TaskObserveApproval) -> bool {
        self.saved.contains(approval)
    }

    pub(crate) fn missing<'a>(
        &self,
        required: impl IntoIterator<Item = &'a TaskObserveApproval>,
    ) -> Vec<TaskObserveApproval> {
        required
            .into_iter()
            .filter(|approval| !self.is_allowed(approval))
            .cloned()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    /// A permanent grant is installed only after its runtime publication succeeds.
    pub(crate) fn grant(&mut self, approvals: &[TaskObserveApproval], choice: ApprovalChoice) {
        if choice != ApprovalChoice::Deny {
            self.invocation.extend(approvals.iter().cloned());
        }
        if choice == ApprovalChoice::Always {
            self.saved.extend(approvals.iter().cloned());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grant(environment: &str, id: &str, byte: char) -> TaskObserveApproval {
        TaskObserveApproval::new(
            environment.into(),
            id.into(),
            format!("sha256:{}", byte.to_string().repeat(64)),
        )
        .unwrap()
    }

    #[test]
    fn matching_is_exact_across_desired_known_and_active_observes() {
        let root = std::env::current_dir().unwrap();
        let configuration = root.join("config.yaml");
        let configuration = configuration.to_str().unwrap();
        let old_configuration = root.join("old").join("config.yaml");
        let desired = grant(configuration, "base/job", 'a');
        let old = grant(configuration, "base/job", 'b');
        let active = grant(old_configuration.to_str().unwrap(), "base/job", 'b');
        let other_id = grant(configuration, "base/other", 'a');
        let mut set = ApprovalSet::new(std::slice::from_ref(&desired));
        assert!(set.is_allowed(&desired));
        assert_eq!(
            set.missing([&desired, &old, &active, &old, &other_id]),
            vec![old.clone(), other_id.clone(), active.clone()]
        );
        set.grant(std::slice::from_ref(&old), ApprovalChoice::Once);
        assert!(set.is_allowed(&old));
        assert!(!set.is_saved(&old));
        assert!(!set.is_allowed(&active));
    }
}
