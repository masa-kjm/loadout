//! Static task normalization and source pinning inside the resolver boundary.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use sha2::{Digest, Sha256};

use super::{ResolvedInstance, ResolvedStore, ResolverContext, ResolverError};
use crate::declaration::task::{
    CaptureSource, CaptureType, ScriptSource, TaskArgument as DeclaredArgument,
    TaskExecution as DeclaredExecution, TaskProperties, TaskRemoval as DeclaredRemoval,
    TaskRun as DeclaredRun, TaskStdin as DeclaredStdin,
};
use crate::domain::ids::{FullyQualifiedResourceId, StoreId};
use crate::domain::paths::{ResolvedPath, SourceRelativePath};
use crate::domain::task::{
    PinnedTaskFile, ResolvedTask, TaskApply, TaskArgument, TaskCaptureField, TaskCaptureSource,
    TaskCaptureType, TaskExecution, TaskInterpreter, TaskProcess, TaskRemoval, TaskRun, TaskScript,
    TaskShell, TaskStdin,
};
use crate::inspection::source::{VerifiedSource, verify_regular_source};

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum TaskSourceRole {
    Observe,
    Apply,
    Remove,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct TaskSourceProof {
    pub(crate) role: TaskSourceRole,
    pub(crate) file: PinnedTaskFile,
    pub(crate) verified: VerifiedSource,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct ResolvedTaskInput {
    pub(super) resource: ResolvedTask,
    pub(super) proofs: Vec<TaskSourceProof>,
}

pub(super) fn resolve_task(
    resource_id: FullyQualifiedResourceId,
    properties: &TaskProperties,
    _instance: &ResolvedInstance,
    context: &ResolverContext,
    stores: &BTreeMap<StoreId, ResolvedStore>,
) -> Result<ResolvedTaskInput, ResolverError> {
    let mut proofs = Vec::new();
    let observe = normalize_execution(
        &resource_id,
        &properties.observe,
        TaskSourceRole::Observe,
        context,
        stores,
        &mut proofs,
    )?;
    let apply_execution = normalize_execution(
        &resource_id,
        &properties.apply,
        TaskSourceRole::Apply,
        context,
        stores,
        &mut proofs,
    )?;
    let capture = properties.apply.capture.as_ref().map(|fields| {
        fields
            .iter()
            .map(|(name, field)| {
                (
                    name.clone(),
                    TaskCaptureField {
                        source: match field.source {
                            CaptureSource::StdoutJson => TaskCaptureSource::StdoutJson,
                        },
                        pointer: field.pointer.clone(),
                        value_type: match field.field_type {
                            CaptureType::String => TaskCaptureType::String,
                            CaptureType::Integer => TaskCaptureType::Integer,
                            CaptureType::Boolean => TaskCaptureType::Boolean,
                        },
                        secret: field.secret,
                        max_bytes: field.max_bytes.map(u32::from),
                    },
                )
            })
            .collect::<BTreeMap<_, _>>()
    });
    let apply = TaskApply {
        execution: apply_execution,
        capture,
    };
    let removal = match &properties.removal {
        DeclaredRemoval::Persistent => TaskRemoval::Persistent,
        DeclaredRemoval::Remove(execution) => TaskRemoval::Remove {
            execution: Box::new(normalize_execution(
                &resource_id,
                execution,
                TaskSourceRole::Remove,
                context,
                stores,
                &mut proofs,
            )?),
        },
    };
    Ok(ResolvedTaskInput {
        resource: ResolvedTask::new(
            resource_id,
            properties.effect_key.clone(),
            observe,
            apply,
            removal,
        ),
        proofs,
    })
}

fn normalize_execution(
    resource_id: &FullyQualifiedResourceId,
    declaration: &DeclaredExecution,
    role: TaskSourceRole,
    context: &ResolverContext,
    stores: &BTreeMap<StoreId, ResolvedStore>,
    proofs: &mut Vec<TaskSourceProof>,
) -> Result<TaskExecution, ResolverError> {
    let path = if let Some(rest) = declaration.working_directory.strip_prefix("~/") {
        context.home_directory().as_path().join(rest)
    } else {
        let path = Path::new(&declaration.working_directory);
        if !path.is_absolute() {
            return Err(invalid(
                resource_id,
                "working_directory must be absolute or home-relative",
            ));
        }
        path.to_path_buf()
    };
    let working_directory = ResolvedPath::new(path)
        .map_err(|error| invalid(resource_id, format!("invalid working_directory: {error}")))?;
    let metadata = fs::metadata(working_directory.as_path()).map_err(|error| {
        invalid(
            resource_id,
            format!("working_directory is unavailable: {error}"),
        )
    })?;
    if !metadata.is_dir() {
        return Err(invalid(resource_id, "working_directory is not a directory"));
    }
    let working_directory = working_directory
        .as_path()
        .to_str()
        .ok_or_else(|| invalid(resource_id, "working_directory must be UTF-8"))?
        .to_owned();

    let run = match &declaration.run {
        DeclaredRun::Process(process) => TaskRun::Process(TaskProcess {
            executable: process.process.executable.clone(),
            arguments: process
                .process
                .arguments
                .iter()
                .map(normalize_argument)
                .collect(),
        }),
        DeclaredRun::Shell(shell) => TaskRun::Shell(TaskShell {
            executable: shell.shell.executable.clone(),
            arguments: shell.shell.arguments.clone(),
            command: shell.shell.command.clone(),
        }),
        DeclaredRun::Script(script) => {
            let mut role_files = BTreeMap::<String, String>::new();
            let source = pin_file(
                resource_id,
                &script.script.source,
                role,
                stores,
                proofs,
                &mut role_files,
            )?;
            let mut helpers = Vec::new();
            let mut seen_helpers = BTreeSet::new();
            for helper in &script.script.helpers {
                let file = pin_file(resource_id, helper, role, stores, proofs, &mut role_files)?;
                if seen_helpers.insert((file.path.clone(), file.hash.clone())) {
                    helpers.push(file);
                }
            }
            helpers
                .sort_by(|left, right| (&left.path, &left.hash).cmp(&(&right.path, &right.hash)));
            TaskRun::Script(TaskScript {
                source,
                helpers,
                interpreter: TaskInterpreter {
                    executable: script.script.interpreter.executable.clone(),
                    arguments: script.script.interpreter.arguments.clone(),
                },
                arguments: script
                    .script
                    .arguments
                    .iter()
                    .map(normalize_argument)
                    .collect(),
            })
        }
    };
    let mut inherit_env = declaration.inherit_env.clone();
    inherit_env.sort();
    Ok(TaskExecution {
        run,
        working_directory,
        inherit_env,
        stdin: match declaration.stdin {
            DeclaredStdin::Closed => TaskStdin::Closed,
            DeclaredStdin::Inherit => TaskStdin::Inherit,
        },
        timeout_seconds: match role {
            TaskSourceRole::Observe => Some(declaration.timeout_seconds.unwrap_or(15)),
            TaskSourceRole::Apply | TaskSourceRole::Remove => declaration.timeout_seconds,
        },
    })
}

fn pin_file(
    resource_id: &FullyQualifiedResourceId,
    declaration: &ScriptSource,
    role: TaskSourceRole,
    stores: &BTreeMap<StoreId, ResolvedStore>,
    proofs: &mut Vec<TaskSourceProof>,
    role_files: &mut BTreeMap<String, String>,
) -> Result<PinnedTaskFile, ResolverError> {
    let store_id = StoreId::parse(declaration.store.clone())
        .map_err(|error| invalid(resource_id, format!("invalid script store ID: {error}")))?;
    let store = stores
        .get(&store_id)
        .ok_or_else(|| ResolverError::MissingStore {
            resource_id: resource_id.clone(),
            store_id,
        })?;
    let source_path = SourceRelativePath::parse(&declaration.path).map_err(|_| {
        invalid(
            resource_id,
            format!("invalid script source path: {}", declaration.path),
        )
    })?;
    let path = source_path.components().join("/");
    let verified = verify_regular_source(&store.root, &source_path).map_err(|source| {
        ResolverError::SourceVerification {
            resource_id: resource_id.clone(),
            source,
        }
    })?;
    let bytes = fs::read(verified.path().as_path()).map_err(|error| {
        invalid(
            resource_id,
            format!("cannot read script source {path}: {error}"),
        )
    })?;
    let hash = format!("sha256:{:x}", Sha256::digest(bytes));
    verify_regular_source(&store.root, &source_path).map_err(|source| {
        ResolverError::SourceVerification {
            resource_id: resource_id.clone(),
            source,
        }
    })?;
    if role_files
        .insert(path.clone(), hash.clone())
        .is_some_and(|previous| previous != hash)
    {
        return Err(invalid(
            resource_id,
            format!("script role has conflicting bytes at {path}"),
        ));
    }
    let file = PinnedTaskFile { path, hash };
    if !proofs
        .iter()
        .any(|proof| proof.role == role && proof.file == file)
    {
        proofs.push(TaskSourceProof {
            role,
            file: file.clone(),
            verified,
        });
    }
    Ok(file)
}

fn normalize_argument(argument: &DeclaredArgument) -> TaskArgument {
    match argument {
        DeclaredArgument::Literal(value) => TaskArgument::Literal(value.clone()),
        DeclaredArgument::ManagedData(reference) => TaskArgument::ManagedData {
            managed_data: reference.managed_data.clone(),
        },
    }
}

fn invalid(resource_id: &FullyQualifiedResourceId, reason: impl Into<String>) -> ResolverError {
    ResolverError::InvalidTask {
        resource_id: resource_id.clone(),
        reason: reason.into(),
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;
    use crate::declaration::environment_config::EnvironmentConfig;
    use crate::domain::desired::ResolvedResource;
    use crate::domain::hashes::{definition_hash, task_definition_hash, task_observe_hash};
    use crate::resolver::{resolve_for_apply, resolve_with_tasks};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    struct Fixture {
        root: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!(
                "loadout-task-resolver-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            for directory in ["home/work", "store/scripts", "profiles", "state", "runtime"] {
                fs::create_dir_all(root.join(directory)).unwrap();
            }
            fs::write(root.join("store/file"), b"file").unwrap();
            fs::write(root.join("store/scripts/setup.sh"), b"setup\n").unwrap();
            fs::write(root.join("store/scripts/helper.sh"), b"helper\n").unwrap();
            fs::write(root.join("config.yaml"), "schema_version: 2\ndefault_profile: base\nprofile_discovery:\n  paths: [profiles]\nstores:\n  scripts:\n    type: local\n    properties: { path: store }\n").unwrap();
            Self { root }
        }
        fn write_profile(&self, body: &str) {
            fs::write(self.root.join("profiles/base.yaml"), body).unwrap();
        }
        fn context(&self) -> ResolverContext {
            ResolverContext::new(
                self.root.join("home"),
                self.root.join("runtime/loadout.yaml"),
                self.root.join("config.yaml"),
                self.root.join("state"),
            )
            .unwrap()
        }
        fn environment(&self) -> EnvironmentConfig {
            EnvironmentConfig::parse(&fs::read_to_string(self.root.join("config.yaml")).unwrap())
                .unwrap()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn process_task() -> &'static str {
        "  job:\n    type: task\n    stage: deploy\n    depends_on: [item]\n    properties:\n      observe:\n        run: { process: { executable: /bin/check, arguments: [status] } }\n        working_directory: ~/work\n      apply:\n        run: { process: { executable: /bin/install, arguments: [install] } }\n        working_directory: ~/work\n      persistent: true\n"
    }

    #[test]
    fn tasks_join_identity_phase_and_dependency_without_a_target() {
        let fixture = Fixture::new();
        fixture.write_profile(&format!("schema_version: 7\nid: base\nstages: {{ build: {{ after: [] }}, deploy: {{ after: [build] }} }}\nresources:\n  item:\n    type: file\n    stage: build\n    properties: {{ kind: file, operation: link, source: {{ store: scripts, path: file }}, target: ~/target }}\n{}", process_task()));
        let context = fixture.context();
        let environment = fixture.environment();
        assert!(matches!(
            resolve_for_apply(&context, &environment, None),
            Err(ResolverError::TaskNotEnabled { .. })
        ));
        let resolved = resolve_with_tasks(&context, &environment, None).unwrap();
        let task = resolved
            .desired()
            .variants()
            .iter()
            .find_map(|resource| match resource {
                ResolvedResource::Task(task) => Some(task),
                _ => None,
            })
            .unwrap();
        assert_eq!(task.resource_id().as_str(), "base/job");
        assert!(matches!(task.observe().timeout_seconds, Some(15)));
        assert_eq!(
            task.observe().working_directory,
            fixture.root.join("home").join("work").to_str().unwrap()
        );
        let job = resolved
            .desired()
            .orchestration()
            .resources()
            .iter()
            .find(|resource| resource.resource_id().as_str() == "base/job")
            .unwrap();
        assert_eq!(job.stage(), Some("stage/base/deploy"));
        assert_eq!(job.depends_on()[0].as_str(), "base/item");
        let file = resolved.desired().resources().first().unwrap();
        assert_eq!(definition_hash(file).unwrap().as_str().len(), 71);
        assert_eq!(task_definition_hash(task).as_str().len(), 71);
        assert_eq!(task_observe_hash(task).as_str().len(), 71);
    }

    #[test]
    fn script_sources_pin_relative_names_and_bytes_and_reject_links() {
        let fixture = Fixture::new();
        let profile = "schema_version: 7\nid: base\nresources:\n  job:\n    type: task\n    properties:\n      observe:\n        run: { script: { source: { store: scripts, path: scripts/setup.sh }, helpers: [{ store: scripts, path: scripts/helper.sh }, { store: scripts, path: scripts/helper.sh }], interpreter: { executable: /bin/sh, arguments: [] }, arguments: [] } }\n        working_directory: ~/work\n      apply:\n        run: { process: { executable: /bin/install, arguments: [] } }\n        working_directory: ~/work\n      persistent: true\n";
        fixture.write_profile(profile);
        let resolved =
            resolve_with_tasks(&fixture.context(), &fixture.environment(), None).unwrap();
        let task = resolved
            .desired()
            .variants()
            .iter()
            .find_map(|resource| match resource {
                ResolvedResource::Task(task) => Some(task),
                _ => None,
            })
            .unwrap();
        let TaskRun::Script(script) = &task.observe().run else {
            panic!("script was normalized");
        };
        assert_eq!(script.source.path, "scripts/setup.sh");
        assert_eq!(script.helpers.len(), 1);
        assert_eq!(
            resolved.verified_task_sources()[task.resource_id()].len(),
            2
        );
        let expected = format!("sha256:{:x}", Sha256::digest(b"setup\n"));
        assert_eq!(script.source.hash, expected);
        let before = task_definition_hash(task);
        let before_observe = task_observe_hash(task);
        fs::write(fixture.root.join("store/scripts/setup.sh"), b"changed\n").unwrap();
        let changed = resolve_with_tasks(&fixture.context(), &fixture.environment(), None).unwrap();
        let changed_task = changed
            .desired()
            .variants()
            .iter()
            .find_map(|resource| match resource {
                ResolvedResource::Task(task) => Some(task),
                _ => None,
            })
            .unwrap();
        assert_ne!(task_definition_hash(changed_task), before);
        assert_ne!(task_observe_hash(changed_task), before_observe);

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            fs::remove_file(fixture.root.join("store/scripts/helper.sh")).unwrap();
            symlink(
                fixture.root.join("store/scripts/setup.sh"),
                fixture.root.join("store/scripts/helper.sh"),
            )
            .unwrap();
            assert!(matches!(
                resolve_with_tasks(&fixture.context(), &fixture.environment(), None),
                Err(ResolverError::SourceVerification { .. })
            ));
        }
    }

    #[test]
    fn helper_matching_script_source_is_retained_in_definition_hash() {
        let fixture = Fixture::new();
        let profile = "schema_version: 7\nid: base\nresources:\n  job:\n    type: task\n    properties:\n      observe:\n        run: { script: { source: { store: scripts, path: scripts/setup.sh }, helpers: [], interpreter: { executable: /bin/sh, arguments: [] }, arguments: [] } }\n        working_directory: ~/work\n      apply:\n        run: { process: { executable: /bin/install, arguments: [] } }\n        working_directory: ~/work\n      persistent: true\n";
        fixture.write_profile(profile);
        let without = resolve_with_tasks(&fixture.context(), &fixture.environment(), None).unwrap();
        let without_task = without
            .desired()
            .variants()
            .iter()
            .find_map(|resource| match resource {
                ResolvedResource::Task(task) => Some(task),
                _ => None,
            })
            .unwrap();
        let before = task_definition_hash(without_task);
        let with_helper = profile.replace("helpers: []", "helpers: [{ store: scripts, path: scripts/setup.sh }, { store: scripts, path: scripts/setup.sh }]");
        fixture.write_profile(&with_helper);
        let resolved =
            resolve_with_tasks(&fixture.context(), &fixture.environment(), None).unwrap();
        let task = resolved
            .desired()
            .variants()
            .iter()
            .find_map(|resource| match resource {
                ResolvedResource::Task(task) => Some(task),
                _ => None,
            })
            .unwrap();
        let TaskRun::Script(script) = &task.observe().run else {
            panic!("script was normalized");
        };
        assert_eq!(script.helpers.len(), 1);
        assert_eq!(script.helpers[0], script.source);
        assert_ne!(task_definition_hash(task), before);
        assert_eq!(
            resolved.verified_task_sources()[task.resource_id()].len(),
            1
        );
    }

    #[test]
    fn named_task_instance_retains_its_stage_and_local_dependency() {
        let fixture = Fixture::new();
        fixture.write_profile(
            "schema_version: 7\nid: base\nincludes: [{ id: child, as: named }]\nstages: { deploy: { after: [] } }\nresources: {}\n",
        );
        fs::write(fixture.root.join("profiles/child.yaml"), format!(
            "schema_version: 7\nid: child\nresources:\n  item:\n    type: file\n    properties: {{ kind: file, operation: link, source: {{ store: scripts, path: file }}, target: ~/target }}\n{}",
            process_task()
        )).unwrap();
        let resolved =
            resolve_with_tasks(&fixture.context(), &fixture.environment(), None).unwrap();
        let job = resolved
            .desired()
            .orchestration()
            .resources()
            .iter()
            .find(|resource| resource.resource_id().as_str() == "base/named/job")
            .unwrap();
        assert_eq!(job.stage(), Some("stage/base/deploy"));
        assert_eq!(job.depends_on()[0].as_str(), "base/named/item");
    }
}
