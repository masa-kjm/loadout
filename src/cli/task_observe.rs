//! Combined task observation permission prompt.

use std::{
    io::{self, BufRead, Write},
    path::Path,
};

use crate::{
    application::queries::TaskObserveRequest,
    authoring::config_use,
    declaration::runtime_config::{RuntimeConfig, TaskObserveApproval},
    domain::task::{TaskActual, TaskObservationSource},
    inspection::task::{ObservationReporter, TaskObservation},
    inspection::task_approval::{ApprovalChoice, ApprovalSet},
};

/// One approval request with the normalized execution shown to the user.
///
/// Owning the presentation lets Desired and durable old observations share one prompt.
pub(crate) struct RequiredObserve {
    pub(crate) approval: TaskObserveApproval,
    execution_json: String,
}

impl RequiredObserve {
    pub(crate) fn from_serialized(approval: TaskObserveApproval, execution_json: String) -> Self {
        Self {
            approval,
            execution_json,
        }
    }

    pub(crate) fn new(
        approval: TaskObserveApproval,
        execution: &impl serde::Serialize,
    ) -> Result<Self, serde_json::Error> {
        Ok(Self::from_serialized(
            approval,
            serde_json::to_string(execution)?,
        ))
    }
}

#[derive(Clone)]
pub(super) struct ObservationSummary {
    pub(super) resource_id: String,
    pub(super) source: TaskObservationSource,
    pub(super) actual: TaskActual,
    pub(super) exit_code: Option<i32>,
    pub(super) stdout_truncated: bool,
    pub(super) stderr_truncated: bool,
}

impl ObservationSummary {
    pub(super) fn new(
        id: &str,
        source: TaskObservationSource,
        observation: &TaskObservation,
    ) -> Self {
        Self {
            resource_id: id.to_owned(),
            source,
            actual: observation.actual,
            exit_code: observation.exit_code,
            stdout_truncated: observation.stdout.truncated,
            stderr_truncated: observation.stderr.truncated,
        }
    }

    pub(super) fn has_diagnostic(&self) -> bool {
        matches!(
            self.actual,
            TaskActual::Unobserved | TaskActual::InspectionError(_)
        ) || self.stdout_truncated
            || self.stderr_truncated
    }

    pub(super) fn render_text(&self, out: &mut impl Write) -> io::Result<()> {
        let comparison = match self.source {
            TaskObservationSource::Desired => "desired-to-actual",
            TaskObservationSource::Old => "known-to-actual",
        };
        writeln!(
            out,
            "task observe {} ({comparison}): {:?}, exit: {:?}, stdout truncated: {}, stderr truncated: {}",
            self.resource_id,
            self.actual,
            self.exit_code,
            self.stdout_truncated,
            self.stderr_truncated,
        )
    }
}

/// Shows only retained prefixes after an explicit output request.
pub(crate) fn render_output(
    out: &mut impl Write,
    resource_id: &str,
    source: TaskObservationSource,
    observation: &TaskObservation,
    show_task_output: bool,
) -> io::Result<()> {
    ObservationSummary::new(resource_id, source, observation).render_text(out)?;
    describe_observation_scope(out)?;
    if show_task_output {
        writeln!(
            out,
            "stdout: {}",
            String::from_utf8_lossy(&observation.stdout.bytes)
        )?;
        writeln!(
            out,
            "stderr: {}",
            String::from_utf8_lossy(&observation.stderr.bytes)
        )?;
    }
    Ok(())
}

pub(super) fn describe_observation_scope(out: &mut impl Write) -> io::Result<()> {
    observation_scope_notice(out, true)
}

fn observation_scope_notice(out: &mut impl Write, permanent_approval: bool) -> io::Result<()> {
    let writes = if permanent_approval {
        "Loadout's observation writes are limited to saving an explicitly permanent approval in machine-local runtime configuration."
    } else {
        "Loadout writes no files during update preview."
    };
    writeln!(
        out,
        "{writes} Observe commands can have external effects, including file writes."
    )?;
    writeln!(
        out,
        "The approval hash excludes current environment variable values and current external executable contents."
    )
}

pub(super) fn warn_raw_output(out: &mut impl Write) -> io::Result<()> {
    writeln!(out, "Task output may contain secrets.")
}

pub(super) fn with_observation_output<T>(
    out: &mut impl Write,
    show_task_output: bool,
    run: impl FnOnce(&mut ObservationReporter<'_>) -> T,
) -> io::Result<T> {
    let mut result = Ok(());
    let report = run(&mut |id, source, observation| {
        if result.is_ok() {
            result = render_output(out, id, source, &observation, show_task_output);
        }
    });
    result.map(|()| report)
}

pub(super) fn read_saved_approvals(path: &Path) -> io::Result<Vec<TaskObserveApproval>> {
    let Some(document) = crate::filesystem::runtime::read(path)? else {
        return Ok(Vec::new());
    };
    let runtime = RuntimeConfig::parse(&document)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    Ok(runtime.approvals().to_vec())
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ScopeNotice {
    PromptOnly,
    ForAllRequests,
    OnceOnly,
}

fn authorize(
    runtime_path: &Path,
    required: &[RequiredObserve],
    allow_observe: bool,
    interactive: bool,
    scope_notice: ScopeNotice,
    input: &mut impl BufRead,
    prompt: &mut impl Write,
) -> io::Result<ApprovalSet> {
    if required.is_empty() {
        return Ok(ApprovalSet::new(&[]));
    }
    let saved = read_saved_approvals(runtime_path)?;
    let mut permissions = ApprovalSet::new(&saved);
    let missing = permissions.missing(required.iter().map(|item| &item.approval));
    if missing.is_empty() || (!interactive && !allow_observe) {
        if scope_notice != ScopeNotice::PromptOnly {
            observation_scope_notice(prompt, scope_notice != ScopeNotice::OnceOnly)?;
            prompt.flush()?;
        }
        return Ok(permissions);
    }
    writeln!(prompt, "Task observations requesting permission:")?;
    let all = required
        .iter()
        .map(|item| item.approval.clone())
        .collect::<std::collections::BTreeSet<_>>();
    for approval in &all {
        let item = required
            .iter()
            .find(|item| item.approval == *approval)
            .expect("missing approval came from required observations");
        writeln!(
            prompt,
            "  {} | {} | {} | saved: {} | {}",
            approval.resource_id(),
            approval.environment_config(),
            approval.observe_hash(),
            if permissions.is_saved(approval) {
                "yes"
            } else {
                "no"
            },
            item.execution_json
        )?;
    }
    writeln!(
        prompt,
        "The author must make observe side-effect-free and accurate; Loadout cannot isolate external effects or detect secrets."
    )?;
    observation_scope_notice(prompt, scope_notice != ScopeNotice::OnceOnly)?;
    if interactive && !allow_observe && scope_notice != ScopeNotice::OnceOnly {
        writeln!(
            prompt,
            "Always saves approvals to {}.",
            runtime_path.display()
        )?;
    }
    if allow_observe {
        prompt.flush()?;
        permissions.grant(&missing, ApprovalChoice::Once);
        return Ok(permissions);
    }
    if scope_notice == ScopeNotice::OnceOnly {
        write!(prompt, "Allow observations? [d]eny / [o]nce: ")?;
    } else {
        write!(prompt, "Allow observations? [d]eny / [o]nce / [a]lways: ")?;
    }
    prompt.flush()?;
    let mut response = String::new();
    input.read_line(&mut response)?;
    let choice = match response.trim().to_ascii_lowercase().as_str() {
        "o" | "once" => ApprovalChoice::Once,
        "a" | "always" if scope_notice != ScopeNotice::OnceOnly => ApprovalChoice::Always,
        _ => ApprovalChoice::Deny,
    };
    if choice == ApprovalChoice::Always {
        let prepared = config_use::prepare_approvals(runtime_path.to_owned(), &missing)
            .map_err(io::Error::other)?;
        config_use::publish(&prepared).map_err(io::Error::other)?;
    }
    permissions.grant(&missing, choice);
    Ok(permissions)
}

/// Presents application-assembled old and new requests in one approval decision.
pub(super) fn authorize_requests(
    runtime_path: &Path,
    requests: &[TaskObserveRequest],
    allow_observe: bool,
    interactive: bool,
    scope_notice: ScopeNotice,
    input: &mut impl BufRead,
    prompt: &mut impl Write,
) -> io::Result<ApprovalSet> {
    let required = requests
        .iter()
        .map(|request| {
            RequiredObserve::from_serialized(
                request.approval.clone(),
                request.execution_json.clone(),
            )
        })
        .collect::<Vec<_>>();
    authorize(
        runtime_path,
        &required,
        allow_observe,
        interactive,
        scope_notice,
        input,
        prompt,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::task::{TaskArgument, TaskExecution, TaskProcess, TaskRun, TaskStdin};
    use std::fs;
    use std::{
        io::Cursor,
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
    };

    static NEXT: AtomicU64 = AtomicU64::new(0);

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "loadout-task-grant-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
        fn approval(&self, id: &str) -> TaskObserveApproval {
            TaskObserveApproval::new(
                self.0.join("config.yaml").to_string_lossy().into_owned(),
                format!("base/{id}"),
                format!("sha256:{}", "0".repeat(64)),
            )
            .unwrap()
        }
        fn execution(&self) -> TaskExecution {
            TaskExecution {
                run: TaskRun::Process(TaskProcess {
                    executable: "/bin/true".into(),
                    arguments: vec![TaskArgument::Literal("a b".into())],
                }),
                working_directory: self.0.to_string_lossy().into_owned(),
                inherit_env: Vec::new(),
                stdin: TaskStdin::Closed,
                timeout_seconds: Some(15),
            }
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[test]
    fn three_choices_and_explicit_flag_have_distinct_writes() {
        let fixture = Fixture::new();
        let runtime = fixture.0.join("runtime/loadout.yaml");
        let execution = fixture.execution();
        let one = fixture.approval("one");
        let two = fixture.approval("two");
        let rows = [
            RequiredObserve::new(one.clone(), &execution).unwrap(),
            RequiredObserve::new(two.clone(), &execution).unwrap(),
        ];
        let mut prompt = Vec::new();
        let denied = authorize(
            &runtime,
            &rows,
            false,
            true,
            ScopeNotice::PromptOnly,
            &mut Cursor::new(b"deny\n"),
            &mut prompt,
        )
        .unwrap();
        assert!(!denied.is_allowed(&one));
        assert!(!runtime.exists());
        let once = authorize(
            &runtime,
            &rows,
            false,
            true,
            ScopeNotice::PromptOnly,
            &mut Cursor::new(b"once\n"),
            &mut Vec::new(),
        )
        .unwrap();
        assert!(once.is_allowed(&one) && once.is_allowed(&two));
        assert!(!runtime.exists());
        let mut explicit_prompt = Vec::new();
        let explicit = authorize(
            &runtime,
            &rows,
            true,
            false,
            ScopeNotice::PromptOnly,
            &mut Cursor::new(b""),
            &mut explicit_prompt,
        )
        .unwrap();
        assert!(explicit.is_allowed(&one));
        assert!(
            String::from_utf8(explicit_prompt)
                .unwrap()
                .contains("base/two")
        );
        assert!(!runtime.exists());
        let noninteractive = authorize(
            &runtime,
            &rows,
            false,
            false,
            ScopeNotice::PromptOnly,
            &mut Cursor::new(b""),
            &mut Vec::new(),
        )
        .unwrap();
        assert!(!noninteractive.is_allowed(&one));
        assert!(!runtime.exists());
        let always = authorize(
            &runtime,
            &rows,
            false,
            true,
            ScopeNotice::PromptOnly,
            &mut Cursor::new(b"always\n"),
            &mut Vec::new(),
        )
        .unwrap();
        assert!(always.is_saved(&one) && always.is_saved(&two));
        let written = fs::read_to_string(&runtime).unwrap();
        assert!(written.contains("schema_version: 2"));
        assert!(!written.contains("config_path:"));
        assert_eq!(RuntimeConfig::parse(&written).unwrap().approvals().len(), 2);
        let mut saved_notice = Vec::new();
        let again = authorize(
            &runtime,
            &rows,
            false,
            false,
            ScopeNotice::ForAllRequests,
            &mut Cursor::new(b""),
            &mut saved_notice,
        )
        .unwrap();
        assert!(again.is_allowed(&one));
        let saved_notice = String::from_utf8(saved_notice).unwrap();
        assert_eq!(
            saved_notice
                .matches("Observe commands can have external effects")
                .count(),
            1
        );
        assert!(!saved_notice.contains("Allow observations?"));
        assert!(prompt.windows(9).any(|part| part == b"saved: no"));
    }

    #[test]
    fn schema_one_is_promoted_and_existing_selection_and_grants_survive() {
        let fixture = Fixture::new();
        let runtime = fixture.0.join("runtime.yaml");
        fs::write(&runtime, "schema_version: 1\nconfig_path: selected.yaml\n").unwrap();
        let execution = fixture.execution();
        let grant = fixture.approval("one");
        let row = [RequiredObserve::new(grant.clone(), &execution).unwrap()];
        let result = authorize(
            &runtime,
            &row,
            false,
            true,
            ScopeNotice::PromptOnly,
            &mut Cursor::new(b"a\n"),
            &mut Vec::new(),
        )
        .unwrap();
        assert!(result.is_allowed(&grant));
        let written = fs::read_to_string(&runtime).unwrap();
        let parsed = RuntimeConfig::parse(&written).unwrap();
        assert_eq!(parsed.config_path(), Some("selected.yaml"));
        assert_eq!(parsed.approvals(), &[grant]);
    }

    #[test]
    fn assembled_old_and_desired_requests_share_one_prompt() {
        let fixture = Fixture::new();
        let runtime = fixture.0.join("runtime.yaml");
        let old = fixture.approval("old");
        let desired = fixture.approval("desired");
        let requests = [
            TaskObserveRequest {
                approval: old.clone(),
                execution_json: r#"{"run":{"process":{"executable":"/old","arguments":[]}}}"#
                    .into(),
            },
            TaskObserveRequest {
                approval: desired.clone(),
                execution_json: r#"{"run":{"process":{"executable":"/desired","arguments":[]}}}"#
                    .into(),
            },
        ];
        let mut prompt = Vec::new();
        let permissions = authorize_requests(
            &runtime,
            &requests,
            false,
            true,
            ScopeNotice::PromptOnly,
            &mut Cursor::new(b"once\n"),
            &mut prompt,
        )
        .unwrap();
        let prompt = String::from_utf8(prompt).unwrap();
        assert_eq!(prompt.matches("Allow observations?").count(), 1);
        assert!(prompt.contains("/old") && prompt.contains("/desired"));
        assert!(permissions.is_allowed(&old) && permissions.is_allowed(&desired));
        assert!(!runtime.exists());
    }

    #[test]
    fn no_task_request_does_not_read_runtime_file() {
        let fixture = Fixture::new();
        let runtime = fixture.0.join("runtime.yaml");
        fs::write(&runtime, "invalid runtime document").unwrap();
        let approvals = authorize_requests(
            &runtime,
            &[],
            false,
            false,
            ScopeNotice::PromptOnly,
            &mut Cursor::new(b""),
            &mut Vec::new(),
        )
        .unwrap();
        assert!(!approvals.is_allowed(&fixture.approval("job")));
        assert_eq!(
            fs::read_to_string(runtime).unwrap(),
            "invalid runtime document"
        );
    }

    #[test]
    fn schema_two_update_retains_existing_approval_and_selection() {
        let fixture = Fixture::new();
        let runtime = fixture.0.join("runtime.yaml");
        let old = fixture.approval("old");
        fs::write(
            &runtime,
            RuntimeConfig::selected_config_with_approvals(
                "selected.yaml",
                std::slice::from_ref(&old),
            )
            .unwrap(),
        )
        .unwrap();
        let execution = fixture.execution();
        let new = fixture.approval("new");
        let row = [RequiredObserve::new(new.clone(), &execution).unwrap()];
        authorize(
            &runtime,
            &row,
            false,
            true,
            ScopeNotice::PromptOnly,
            &mut Cursor::new(b"always\n"),
            &mut Vec::new(),
        )
        .unwrap();
        let written = fs::read_to_string(&runtime).unwrap();
        let parsed = RuntimeConfig::parse(&written).unwrap();
        assert_eq!(parsed.config_path(), Some("selected.yaml"));
        assert_eq!(parsed.approvals().len(), 2);
        assert!(parsed.approvals().contains(&old));
        assert!(parsed.approvals().contains(&new));
    }

    #[test]
    fn publication_failure_never_returns_an_observation_grant() {
        let fixture = Fixture::new();
        struct CollideOnApproval {
            parent: PathBuf,
            response: Cursor<&'static [u8]>,
        }

        impl io::Read for CollideOnApproval {
            fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
                self.response.read(buffer)
            }
        }

        impl BufRead for CollideOnApproval {
            fn fill_buf(&mut self) -> io::Result<&[u8]> {
                self.response.fill_buf()
            }

            fn consume(&mut self, amount: usize) {
                self.response.consume(amount);
            }

            fn read_line(&mut self, line: &mut String) -> io::Result<usize> {
                fs::write(&self.parent, "external entry")?;
                self.response.read_line(line)
            }
        }

        let runtime = fixture.0.join("runtime/loadout.yaml");
        let parent = runtime.parent().unwrap().to_owned();
        let execution = fixture.execution();
        let row = [RequiredObserve::new(fixture.approval("one"), &execution).unwrap()];
        let mut input = CollideOnApproval {
            parent: parent.clone(),
            response: Cursor::new(b"always\n"),
        };
        let mut prompt = Vec::new();
        assert!(
            authorize(
                &runtime,
                &row,
                false,
                true,
                ScopeNotice::PromptOnly,
                &mut input,
                &mut prompt
            )
            .is_err()
        );
        assert!(
            String::from_utf8(prompt)
                .unwrap()
                .contains("Allow observations?")
        );
        assert_eq!(fs::read_to_string(parent).unwrap(), "external entry");
        assert!(!runtime.exists());
    }

    #[test]
    fn output_requires_explicit_request_and_reports_truncation() {
        let observation = TaskObservation {
            actual: crate::domain::task::TaskActual::Unsatisfied,
            exit_code: Some(1),
            stdout: crate::inspection::task::OutputPrefix {
                bytes: b"visible".to_vec(),
                truncated: true,
            },
            stderr: crate::inspection::task::OutputPrefix {
                bytes: b"diagnostic".to_vec(),
                truncated: false,
            },
        };
        let mut hidden = Vec::new();
        render_output(
            &mut hidden,
            "base/job",
            TaskObservationSource::Desired,
            &observation,
            false,
        )
        .unwrap();
        let hidden = String::from_utf8(hidden).unwrap();
        assert!(hidden.contains("stdout truncated: true"));
        assert!(!hidden.contains("visible"));
        let mut shown = Vec::new();
        render_output(
            &mut shown,
            "base/job",
            TaskObservationSource::Desired,
            &observation,
            true,
        )
        .unwrap();
        let shown = String::from_utf8(shown).unwrap();
        assert!(shown.contains("stdout: visible"));
        assert!(shown.contains("stderr: diagnostic"));
    }
}
