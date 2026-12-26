//! Static task normalization and source pinning inside the resolver boundary.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use sha2::{Digest, Sha256};

use super::{ResolvedInstance, ResolverContext, ResolverError, resolve_string_parameter};
use crate::declaration::task::{
    CaptureSource, CaptureType, ScriptSource, TaskArgument as DeclaredArgument, TaskEffectKey,
    TaskExecution as DeclaredExecution, TaskProperties, TaskRemoval as DeclaredRemoval,
    TaskRun as DeclaredRun, TaskStdin as DeclaredStdin, validate_effect_key,
};
use crate::domain::ids::{FullyQualifiedResourceId, StoreId};
use crate::domain::paths::{ResolvedPath, SourceRelativePath};
use crate::domain::task::{
    PinnedTaskFile, ResolvedTask, TaskApply, TaskArgument, TaskCaptureField, TaskCaptureSource,
    TaskCaptureType, TaskExecution, TaskInterpreter, TaskProcess, TaskRemoval, TaskRun, TaskScript,
    TaskShell, TaskStdin,
};
use crate::inspection::source::{PhysicalStoreRoot, VerifiedSource, verify_regular_source};

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum TaskSourceRole {
    Observe,
    Apply,
    Remove,
    Update,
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
    pub(super) update: Option<BoundTaskUpdate>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct BoundTaskUpdate {
    declaration: DeclaredExecution,
    arguments: Vec<TaskArgument>,
    working_directory: String,
    stores: BTreeMap<StoreId, PhysicalStoreRoot>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct PinnedTaskUpdate {
    pub(crate) execution: TaskExecution,
    pub(crate) proofs: Vec<TaskSourceProof>,
}

impl BoundTaskUpdate {
    pub(super) fn pin(
        &self,
        resource_id: &FullyQualifiedResourceId,
    ) -> Result<PinnedTaskUpdate, ResolverError> {
        let mut proofs = Vec::new();
        let execution = normalize_execution(
            resource_id,
            &self.declaration,
            TaskSourceRole::Update,
            self.arguments.clone(),
            self.working_directory.clone(),
            &mut |id, resource_id| {
                self.stores
                    .get(id)
                    .cloned()
                    .ok_or_else(|| ResolverError::MissingStore {
                        resource_id: resource_id.clone(),
                        store_id: id.clone(),
                    })
            },
            &mut proofs,
        )?;
        Ok(PinnedTaskUpdate { execution, proofs })
    }
}

type TaskStoreLookup<'a> =
    dyn FnMut(&StoreId, &FullyQualifiedResourceId) -> Result<PhysicalStoreRoot, ResolverError> + 'a;

pub(super) fn resolve_task(
    resource_id: FullyQualifiedResourceId,
    properties: &TaskProperties,
    instance: &ResolvedInstance,
    context: &ResolverContext,
    store: &mut TaskStoreLookup<'_>,
) -> Result<ResolvedTaskInput, ResolverError> {
    // Check every reference before pinning sources for any execution in this task.
    let effect_key = resolve_effect_key(&resource_id, properties, instance)?;
    let observe_arguments = resolve_arguments(
        &resource_id,
        &properties.observe,
        TaskSourceRole::Observe,
        instance,
    )?;
    let apply_arguments = resolve_arguments(
        &resource_id,
        &properties.apply,
        TaskSourceRole::Apply,
        instance,
    )?;
    let removal = match &properties.removal {
        DeclaredRemoval::Persistent => None,
        DeclaredRemoval::Remove(execution) => Some((
            execution,
            resolve_arguments(&resource_id, execution, TaskSourceRole::Remove, instance)?,
        )),
    };
    let update = properties
        .update
        .as_ref()
        .map(|execution| bind_task_update(&resource_id, execution, instance, context, store))
        .transpose()?;

    let mut proofs = Vec::new();
    let observe = normalize_execution(
        &resource_id,
        &properties.observe,
        TaskSourceRole::Observe,
        observe_arguments,
        bind_working_directory(&resource_id, &properties.observe, context)?,
        store,
        &mut proofs,
    )?;
    let apply_execution = normalize_execution(
        &resource_id,
        &properties.apply,
        TaskSourceRole::Apply,
        apply_arguments,
        bind_working_directory(&resource_id, &properties.apply, context)?,
        store,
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
    let removal = match removal {
        None => TaskRemoval::Persistent,
        Some((execution, arguments)) => TaskRemoval::Remove {
            execution: Box::new(normalize_execution(
                &resource_id,
                execution,
                TaskSourceRole::Remove,
                arguments,
                bind_working_directory(&resource_id, execution, context)?,
                store,
                &mut proofs,
            )?),
        },
    };
    Ok(ResolvedTaskInput {
        resource: ResolvedTask::new(resource_id, effect_key, observe, apply, removal),
        proofs,
        update,
    })
}

fn bind_task_update(
    resource_id: &FullyQualifiedResourceId,
    declaration: &DeclaredExecution,
    instance: &ResolvedInstance,
    context: &ResolverContext,
    store: &mut TaskStoreLookup<'_>,
) -> Result<BoundTaskUpdate, ResolverError> {
    let arguments = resolve_arguments(resource_id, declaration, TaskSourceRole::Update, instance)?;
    let working_directory = bind_working_directory(resource_id, declaration, context)?;
    let mut stores = BTreeMap::new();
    if let DeclaredRun::Script(script) = &declaration.run {
        for file in std::iter::once(&script.script.source).chain(&script.script.helpers) {
            let (root, path) = bind_script_source(resource_id, file, &mut |id, resource_id| {
                let root = store(id, resource_id)?;
                stores.insert(id.clone(), root.clone());
                Ok(root)
            })?;
            super::bind_source_path(&root, &path)?;
        }
    }
    Ok(BoundTaskUpdate {
        declaration: declaration.clone(),
        arguments,
        working_directory,
        stores,
    })
}

fn normalize_execution(
    resource_id: &FullyQualifiedResourceId,
    declaration: &DeclaredExecution,
    role: TaskSourceRole,
    arguments: Vec<TaskArgument>,
    working_directory: String,
    store: &mut TaskStoreLookup<'_>,
    proofs: &mut Vec<TaskSourceProof>,
) -> Result<TaskExecution, ResolverError> {
    let metadata = fs::metadata(&working_directory).map_err(|error| {
        invalid(
            resource_id,
            format!("working_directory is unavailable: {error}"),
        )
    })?;
    if !metadata.is_dir() {
        return Err(invalid(resource_id, "working_directory is not a directory"));
    }
    let run = match &declaration.run {
        DeclaredRun::Process(process) => TaskRun::Process(TaskProcess {
            executable: process.process.executable.clone(),
            arguments,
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
                store,
                proofs,
                &mut role_files,
            )?;
            let mut helpers = Vec::new();
            let mut seen_helpers = BTreeSet::new();
            for helper in &script.script.helpers {
                let file = pin_file(resource_id, helper, role, store, proofs, &mut role_files)?;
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
                arguments,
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
            TaskSourceRole::Apply | TaskSourceRole::Remove | TaskSourceRole::Update => {
                declaration.timeout_seconds
            }
        },
    })
}

fn resolve_effect_key(
    resource_id: &FullyQualifiedResourceId,
    properties: &TaskProperties,
    instance: &ResolvedInstance,
) -> Result<Option<String>, ResolverError> {
    Ok(match &properties.effect_key {
        None => None,
        Some(TaskEffectKey::Literal(value)) => Some(value.clone()),
        Some(TaskEffectKey::Parameter(name)) => {
            let key = resolve_string_parameter(
                name,
                instance,
                instance.definition.as_str(),
                "properties.effect_key",
            )?;
            validate_effect_key(key).map_err(|reason| invalid(resource_id, reason))?;
            Some(key.to_owned())
        }
    })
}

fn bind_working_directory(
    resource_id: &FullyQualifiedResourceId,
    declaration: &DeclaredExecution,
    context: &ResolverContext,
) -> Result<String, ResolverError> {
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
    Ok(working_directory
        .as_path()
        .to_str()
        .ok_or_else(|| invalid(resource_id, "working_directory must be UTF-8"))?
        .to_owned())
}

/// Validates bound Task declarations without observing working directories or script files.
pub(super) fn validate_migration_task(
    resource_id: &FullyQualifiedResourceId,
    properties: &TaskProperties,
    instance: &ResolvedInstance,
    context: &ResolverContext,
    store: &mut TaskStoreLookup<'_>,
) -> Result<(), ResolverError> {
    resolve_effect_key(resource_id, properties, instance)?;
    let removal = match &properties.removal {
        DeclaredRemoval::Persistent => None,
        DeclaredRemoval::Remove(execution) => Some((TaskSourceRole::Remove, execution.as_ref())),
    };
    for (role, execution) in [
        (TaskSourceRole::Observe, &properties.observe),
        (TaskSourceRole::Apply, &properties.apply),
    ]
    .into_iter()
    .chain(removal)
    .chain(
        properties
            .update
            .as_ref()
            .map(|execution| (TaskSourceRole::Update, execution)),
    ) {
        resolve_arguments(resource_id, execution, role, instance)?;
        bind_working_directory(resource_id, execution, context)?;
        if let DeclaredRun::Script(script) = &execution.run {
            for file in std::iter::once(&script.script.source).chain(&script.script.helpers) {
                let (root, path) = bind_script_source(resource_id, file, store)?;
                super::bind_source_path(&root, &path)?;
            }
        }
    }
    Ok(())
}

fn bind_script_source(
    resource_id: &FullyQualifiedResourceId,
    declaration: &ScriptSource,
    store: &mut TaskStoreLookup<'_>,
) -> Result<(PhysicalStoreRoot, SourceRelativePath), ResolverError> {
    let store_id = StoreId::parse(declaration.store.clone())
        .map_err(|error| invalid(resource_id, format!("invalid script store ID: {error}")))?;
    let store = store(&store_id, resource_id)?;
    let source_path = SourceRelativePath::parse(&declaration.path).map_err(|_| {
        invalid(
            resource_id,
            format!("invalid script source path: {}", declaration.path),
        )
    })?;
    Ok((store, source_path))
}

fn pin_file(
    resource_id: &FullyQualifiedResourceId,
    declaration: &ScriptSource,
    role: TaskSourceRole,
    store: &mut TaskStoreLookup<'_>,
    proofs: &mut Vec<TaskSourceProof>,
    role_files: &mut BTreeMap<String, String>,
) -> Result<PinnedTaskFile, ResolverError> {
    let (store, source_path) = bind_script_source(resource_id, declaration, store)?;
    let path = source_path.components().join("/");
    let verified = verify_regular_source(&store, &source_path).map_err(|source| {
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
    verify_regular_source(&store, &source_path).map_err(|source| {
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

fn resolve_arguments(
    resource_id: &FullyQualifiedResourceId,
    execution: &DeclaredExecution,
    role: TaskSourceRole,
    instance: &ResolvedInstance,
) -> Result<Vec<TaskArgument>, ResolverError> {
    let (process_field, script_field) = match role {
        TaskSourceRole::Observe => (
            "properties.observe.run.process.arguments",
            "properties.observe.run.script.arguments",
        ),
        TaskSourceRole::Apply => (
            "properties.apply.run.process.arguments",
            "properties.apply.run.script.arguments",
        ),
        TaskSourceRole::Remove => (
            "properties.remove.run.process.arguments",
            "properties.remove.run.script.arguments",
        ),
        TaskSourceRole::Update => (
            "properties.update.run.process.arguments",
            "properties.update.run.script.arguments",
        ),
    };
    let (arguments, field) = match &execution.run {
        DeclaredRun::Process(run) => (&run.process.arguments, process_field),
        DeclaredRun::Script(run) => (&run.script.arguments, script_field),
        DeclaredRun::Shell(_) => return Ok(Vec::new()),
    };
    arguments
        .iter()
        .enumerate()
        .map(|(index, argument)| {
            Ok(match argument {
                DeclaredArgument::Literal(value) => TaskArgument::Literal(value.clone()),
                DeclaredArgument::ManagedData(reference) => TaskArgument::ManagedData {
                    managed_data: reference.managed_data.clone(),
                },
                DeclaredArgument::Parameter(name) => {
                    let value = resolve_string_parameter(
                        name,
                        instance,
                        instance.definition.as_str(),
                        field,
                    )?;
                    if value.contains('\0') {
                        return Err(invalid(
                            resource_id,
                            format!("{field}[{index}]: resolved parameter must not contain NUL"),
                        ));
                    }
                    TaskArgument::Literal(value.to_owned())
                }
            })
        })
        .collect()
}

fn invalid(resource_id: &FullyQualifiedResourceId, reason: impl Into<String>) -> ResolverError {
    ResolverError::InvalidTask {
        resource_id: resource_id.clone(),
        reason: reason.into(),
    }
}

#[cfg(test)]
mod tests {
    use crate::schema_generation::{CURRENT_MANAGED_GENERATION, current_profile};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;
    use crate::declaration::environment_config::EnvironmentConfig;
    use crate::declaration::profile::ProfileDeclaration;
    use crate::domain::desired::ResolvedResource;
    use crate::domain::hashes::{
        definition_hash, desired_hash, task_definition_hash, task_observe_hash,
    };
    use crate::resolver::{
        ResolvedApplyInput, resolve_for_apply, resolve_with_tasks, validate_migration_inventory,
    };
    use crate::state::task_artifact::{publish_task_artifact, verify_task_artifact};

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

    const PARAMETER_ROOT: &str = current_profile!("
id: base
includes:
  - id: forward
    as: outer
    with: { observation: 'space and \"quotes\"', installation: 'apply value', deletion: 'remove value', effect: example:key, empty: '' }
resources: {}
");

    fn parameter_fixture(script: bool) -> (Fixture, String) {
        let fixture = Fixture::new();
        fixture.write_profile(PARAMETER_ROOT);
        fs::write(
            fixture.root.join("profiles/forward.yaml"),
            current_profile!("
id: forward
parameters: { observation: string, installation: string, deletion: string, effect: string, empty: string }
includes:
  - id: tool
    as: inner
    with: { observation: { parameter: observation }, installation: { parameter: installation }, deletion: { parameter: deletion }, effect: { parameter: effect }, empty: { parameter: empty } }
resources: {}
"),
        )
        .unwrap();
        let execution = |parameter, data| {
            let arguments = format!(
                "[first, {{ parameter: empty }}, {{ parameter: {parameter} }}, 'literal {{ parameter: text }}'{data}]"
            );
            let run = if script {
                format!(
                    "script: {{ source: {{ store: scripts, path: scripts/setup.sh }}, helpers: [], interpreter: {{ executable: /bin/sh, arguments: [] }}, arguments: {arguments} }}"
                )
            } else {
                format!("process: {{ executable: /bin/tool, arguments: {arguments} }}")
            };
            format!("working_directory: ~/work, run: {{ {run} }}")
        };
        let observe = execution("observation", "");
        let apply = execution("installation", "");
        let remove = execution("deletion", ", { managed_data: token }");
        let tool = format!(
            "\
schema_version: {CURRENT_MANAGED_GENERATION}
id: tool
parameters: {{ observation: string, installation: string, deletion: string, effect: string, empty: string }}
resources:
  job:
    type: task
    properties:
      effect_key: {{ parameter: effect }}
      observe: {{ {observe} }}
      apply: {{ {apply}, capture: {{ token: {{ source: stdout_json, pointer: /token, type: string, secret: false, max_bytes: 32 }} }} }}
      remove: {{ {remove} }}
"
        );
        fixture.write_tool(&tool);
        (fixture, tool)
    }

    impl Fixture {
        fn write_tool(&self, body: &str) {
            fs::write(self.root.join("profiles/tool.yaml"), body).unwrap();
        }

        fn resolve(&self) -> Result<ResolvedApplyInput, ResolverError> {
            resolve_with_tasks(&self.context(), &self.environment(), None)
        }

        fn validate_inventory(&self) -> Result<(), ResolverError> {
            let declarations = ["base", "forward", "tool"]
                .into_iter()
                .map(|name| {
                    let path = self.root.join("profiles").join(format!("{name}.yaml"));
                    let declaration =
                        ProfileDeclaration::parse(&fs::read_to_string(&path).unwrap()).unwrap();
                    (
                        crate::domain::ids::ProfileId::parse(name.to_owned()).unwrap(),
                        (declaration, path),
                    )
                })
                .collect();
            validate_migration_inventory(
                &self.context(),
                &self.environment(),
                &declarations,
                7,
                Some("base"),
            )
        }
    }

    fn only_task(resolved: &ResolvedApplyInput) -> &ResolvedTask {
        let [ResolvedResource::Task(task)] = resolved.desired().variants() else {
            panic!("expected one resolved task");
        };
        task
    }

    #[test]
    fn task_update_pins_inputs_only_on_request_and_preserves_management_hashes() {
        let (fixture, tool) = parameter_fixture(false);
        let baseline = fixture.resolve().unwrap();
        let id = only_task(&baseline).resource_id();
        assert!(baseline.task_update_ids().next().is_none());
        let update = "      update:
        run:
          script:
            source: { store: scripts, path: scripts/refresh tools.sh }
            helpers: [{ store: scripts, path: scripts/helper.sh }]
            interpreter: { executable: /bin/sh, arguments: [fixed] }
            arguments: [first, { parameter: installation }]
        working_directory: ~/work
        inherit_env: [Z_LAST, A_FIRST]
";
        let hashes = |input: &ResolvedApplyInput| {
            (
                desired_hash(input.desired()).unwrap(),
                task_definition_hash(only_task(input)),
                task_observe_hash(only_task(input)),
            )
        };
        let declared = format!("{tool}{update}");
        fixture.write_tool(&declared);
        let resolved = fixture.resolve().unwrap();
        assert_eq!(resolved.task_update_ids().collect::<Vec<_>>(), [id]);
        assert_eq!(hashes(&resolved), hashes(&baseline));
        assert!(
            resolved.verified_task_sources()[id]
                .iter()
                .all(|proof| proof.role != TaskSourceRole::Update)
        );
        assert!(matches!(
            resolved.pin_task_update(id),
            Err(ResolverError::SourceVerification { .. })
        ));

        let path = fixture.root.join("store/scripts/refresh tools.sh");
        fs::write(&path, b"refresh\n").unwrap();
        let pinned = resolved.pin_task_update(id).unwrap().unwrap();
        assert_eq!(pinned.execution.inherit_env, ["A_FIRST", "Z_LAST"]);
        let TaskRun::Script(script) = &pinned.execution.run else {
            panic!("expected script update");
        };
        assert_eq!(script.source.path, "scripts/refresh tools.sh");
        assert_eq!(script.interpreter.arguments, ["fixed"]);
        assert_eq!(
            script.arguments,
            ["first", "apply value"].map(|arg| TaskArgument::Literal(arg.to_owned()))
        );
        assert_eq!(pinned.proofs.len(), 2);
        assert!(
            pinned
                .proofs
                .iter()
                .all(|proof| proof.role == TaskSourceRole::Update)
        );

        fs::write(&path, b"new script bytes\n").unwrap();
        let changed_script = resolved.pin_task_update(id).unwrap().unwrap();
        assert_ne!(pinned.execution, changed_script.execution);
        fixture.write_tool(&format!(
            "{tool}{}",
            update.replace("arguments: [first,", "arguments: [next,")
        ));
        let changed_argument = fixture.resolve().unwrap();
        assert_ne!(
            changed_argument
                .pin_task_update(id)
                .unwrap()
                .unwrap()
                .execution,
            changed_script.execution
        );
        assert_eq!(hashes(&changed_argument), hashes(&baseline));
        fixture.write_tool(&format!("{tool}{}", update.replace("~/work", "~/missing")));
        let unavailable_cwd = fixture.resolve().unwrap();
        assert_eq!(hashes(&unavailable_cwd), hashes(&baseline));
        assert!(matches!(
            unavailable_cwd.pin_task_update(id),
            Err(ResolverError::InvalidTask { reason, .. }) if reason.contains("working_directory is unavailable")
        ));
        fixture.write_tool(&format!(
            "{tool}{}",
            update.replace("parameter: installation", "parameter: undeclared")
        ));
        assert!(matches!(
            fixture.resolve(),
            Err(ResolverError::UndeclaredParameterReference { property, .. })
                if property == "properties.update.run.script.arguments"
        ));
        fixture.write_tool(&tool);
        let removed = fixture.resolve().unwrap();
        assert!(removed.pin_task_update(id).unwrap().is_none());
        assert_eq!(hashes(&removed), hashes(&baseline));
        fixture.write_tool(&tool.replace("executable: /bin/tool", "executable: /bin/changed"));
        let changed_management = fixture.resolve().unwrap();
        assert_ne!(hashes(&changed_management), hashes(&baseline));
    }

    #[test]
    fn task_parameters_preserve_arguments_hashes_and_artifact_manifests() {
        for script in [false, true] {
            let (fixture, tool) = parameter_fixture(script);
            let resolved = fixture.resolve().unwrap();
            let task = only_task(&resolved);
            assert_eq!(task.resource_id().as_str(), "base/outer/inner/job");
            assert_eq!(task.effect_key(), Some("example:key"));
            let TaskRemoval::Remove { execution } = task.removal() else {
                panic!("expected removal");
            };
            for (execution, value, managed) in [
                (task.observe(), "space and \"quotes\"", false),
                (&task.apply().execution, "apply value", false),
                (execution.as_ref(), "remove value", true),
            ] {
                let arguments = match &execution.run {
                    TaskRun::Process(run) => {
                        assert!(!script);
                        &run.arguments
                    }
                    TaskRun::Script(run) => {
                        assert!(script);
                        &run.arguments
                    }
                    TaskRun::Shell(_) => panic!("unexpected shell"),
                };
                let mut expected = ["first", "", value, "literal { parameter: text }"]
                    .map(|value| TaskArgument::Literal(value.to_owned()))
                    .to_vec();
                if managed {
                    expected.push(TaskArgument::ManagedData {
                        managed_data: "token".into(),
                    });
                }
                assert_eq!(arguments, &expected);
            }
            fixture.validate_inventory().unwrap();

            let literal = tool
                .replace("{ parameter: effect }", "example:key")
                .replace("{ parameter: empty }", "''")
                .replace("{ parameter: observation }", "'space and \"quotes\"'")
                .replace("{ parameter: installation }", "'apply value'")
                .replace("{ parameter: deletion }", "'remove value'");
            fixture.write_tool(&literal);
            let literal = fixture.resolve().unwrap();
            let literal_task = only_task(&literal);
            assert_eq!(task, literal_task);
            assert_eq!(
                task_definition_hash(task),
                task_definition_hash(literal_task)
            );
            assert_eq!(task_observe_hash(task), task_observe_hash(literal_task));

            let publish = |input: &ResolvedApplyInput| {
                let task = only_task(input);
                let state = fixture.root.join("state");
                let reference = publish_task_artifact(
                    &state,
                    task,
                    input
                        .verified_task_sources()
                        .get(task.resource_id())
                        .map(Vec::as_slice)
                        .unwrap_or(&[]),
                )
                .unwrap();
                let manifest = verify_task_artifact(&state, task.resource_id(), &reference)
                    .unwrap()
                    .manifest()
                    .clone();
                (reference, manifest)
            };
            assert_eq!(publish(&resolved), publish(&literal));

            fixture.write_tool(&tool.replace("{ parameter: effect }", "'{ parameter: literal }'"));
            let literal_key = fixture.resolve().unwrap();
            assert_eq!(
                only_task(&literal_key).effect_key(),
                Some("{ parameter: literal }")
            );

            fixture.write_tool(&tool);
            for (original, changes_observe) in [
                ("'space and \"quotes\"'", true),
                ("'apply value'", false),
                ("'remove value'", false),
                ("example:key", false),
            ] {
                fixture.write_profile(&PARAMETER_ROOT.replace(original, "'changed'"));
                let changed = fixture.resolve().unwrap();
                let changed = only_task(&changed);
                assert_ne!(task_definition_hash(changed), task_definition_hash(task));
                assert_eq!(
                    task_observe_hash(changed) != task_observe_hash(task),
                    changes_observe
                );
            }
        }
    }

    #[test]
    fn task_references_require_a_defining_instance_string_binding() {
        let (fixture, tool) = parameter_fixture(false);
        fixture.write_tool(&tool.replace("{ parameter: observation }", "{ parameter: missing }"));
        assert!(matches!(
            fixture.resolve(),
            Err(ResolverError::UndeclaredParameterReference { defining_profile, instance, property, parameter })
                if defining_profile == "tool" && instance == "base/outer/inner"
                    && property == "properties.observe.run.process.arguments" && parameter == "missing"
        ));
        assert!(matches!(
            fixture.validate_inventory(),
            Err(ResolverError::InvalidMigrationCandidate { reason, .. })
                if reason.contains("properties.observe.run.process.arguments") && reason.contains("missing")
        ));

        fixture.write_tool(&tool.replace("observation: string", "observation: integer"));
        let forward = fixture.root.join("profiles/forward.yaml");
        let profile = fs::read_to_string(&forward)
            .unwrap()
            .replace("observation: string", "observation: integer");
        fs::write(forward, profile).unwrap();
        fixture.write_profile(&PARAMETER_ROOT.replace("'space and \"quotes\"'", "42"));
        assert!(matches!(
            fixture.resolve(),
            Err(ResolverError::InvalidPropertyValue { defining_profile, property, reason, .. })
                if defining_profile == "tool" && property == "properties.observe.run.process.arguments"
                    && reason == "resolved parameter must be a string"
        ));
        fixture.write_profile(PARAMETER_ROOT);
        assert!(matches!(
            fixture.resolve(),
            Err(ResolverError::InvalidParameterBinding { parameter, .. }) if parameter == "observation"
        ));
    }

    #[test]
    fn task_references_validate_nul_and_effect_key_bounds_before_source_pinning() {
        for script in [false, true] {
            let (fixture, tool) = parameter_fixture(script);
            let form = if script { "script" } else { "process" };
            for (original, role) in [
                ("'space and \"quotes\"'", "observe"),
                ("'apply value'", "apply"),
                ("'remove value'", "remove"),
            ] {
                fixture.write_profile(&PARAMETER_ROOT.replace(original, "\"\\0\""));
                assert!(matches!(
                    fixture.resolve(),
                    Err(ResolverError::InvalidTask { resource_id, reason })
                        if resource_id.as_str() == "base/outer/inner/job"
                            && reason.contains(&format!("properties.{role}.run.{form}.arguments[2]"))
                            && reason.contains("NUL")
                ));
            }
            for count in [0, 1, 256, 257] {
                let key = format!("'{}'", "é".repeat(count));
                fixture.write_profile(&PARAMETER_ROOT.replace("example:key", &key));
                let resolved = fixture.resolve();
                if (1..=256).contains(&count) {
                    assert_eq!(
                        only_task(&resolved.unwrap()).effect_key(),
                        Some("é".repeat(count).as_str())
                    );
                } else {
                    assert!(matches!(
                        resolved,
                        Err(ResolverError::InvalidTask { reason, .. }) if reason.contains("effect_key")
                    ));
                }
            }
            fixture.write_profile(PARAMETER_ROOT);
            fixture.write_tool(&tool.replace("{ parameter: deletion }", "\"\\0\""));
            let literal = fixture.resolve().unwrap();
            let TaskRemoval::Remove { execution } = only_task(&literal).removal() else {
                panic!("expected removal");
            };
            let arguments = match &execution.run {
                TaskRun::Process(run) => &run.arguments,
                TaskRun::Script(run) => &run.arguments,
                TaskRun::Shell(_) => panic!("unexpected shell"),
            };
            assert_eq!(arguments[2], TaskArgument::Literal("\0".into()));
            let token = BTreeMap::from([("token".to_owned(), "captured".into())]);
            let store = fixture.root.join("store");
            assert!(matches!(
                crate::executor::task::preflight(
                    execution,
                    crate::executor::task::TaskRole::Remove,
                    script.then_some(store.as_path()),
                    Some(&token),
                    None,
                ),
                Err(crate::executor::task::TaskPreflightError::InvalidArgument)
            ));
        }

        let (fixture, tool) = parameter_fixture(true);
        fixture.write_tool(&tool.replacen("scripts/setup.sh", "scripts/missing.sh", 1));
        assert!(matches!(
            fixture.resolve(),
            Err(ResolverError::SourceVerification { .. })
        ));
        fixture.write_profile(&PARAMETER_ROOT.replace("'remove value'", "\"\\0\""));
        assert!(matches!(
            fixture.resolve(),
            Err(ResolverError::InvalidTask { reason, .. }) if reason.contains("properties.remove.run.script.arguments[2]")
        ));
    }

    #[cfg(unix)]
    #[test]
    fn literal_argument_nul_reaches_existing_observe_and_apply_checks() {
        use crate::domain::task::{TaskActual, TaskInspectionError};
        use crate::executor::task::{TaskPreflightError, TaskRole, preflight};
        use crate::inspection::task::{observe, prepare};

        let (fixture, tool) = parameter_fixture(false);
        fixture.write_tool(
            &tool
                .replace("/bin/tool", "/usr/bin/true")
                .replace("{ parameter: observation }", "\"\\0\"")
                .replace("{ parameter: installation }", "\"\\0\""),
        );
        let resolved = fixture.resolve().unwrap();
        let task = only_task(&resolved);
        prepare(task.observe(), None).expect("the observe executable must resolve before launch");
        let observation = observe(task.observe(), true, None);
        assert_eq!(
            observation.actual,
            TaskActual::InspectionError(TaskInspectionError::Unavailable)
        );
        assert_eq!(observation.exit_code, None);
        assert!(matches!(
            preflight(&task.apply().execution, TaskRole::Apply, None, None, None),
            Err(TaskPreflightError::InvalidArgument)
        ));
    }

    #[test]
    fn tasks_join_identity_phase_and_dependency_without_a_target() {
        let fixture = Fixture::new();
        fixture.write_profile(&format!("schema_version: {CURRENT_MANAGED_GENERATION}\nid: base\nstages: {{ build: {{ after: [] }}, deploy: {{ after: [build] }} }}\nresources:\n  item:\n    type: file\n    stage: build\n    properties: {{ kind: file, operation: link, source: {{ store: scripts, path: file }}, target: ~/target }}\n{}", process_task()));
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
        let profile = current_profile!(
            "\nid: base\nresources:\n  job:\n    type: task\n    properties:\n      observe:\n        run: { script: { source: { store: scripts, path: scripts/setup.sh }, helpers: [{ store: scripts, path: scripts/helper.sh }, { store: scripts, path: scripts/helper.sh }], interpreter: { executable: /bin/sh, arguments: [] }, arguments: [] } }\n        working_directory: ~/work\n      apply:\n        run: { process: { executable: /bin/install, arguments: [] } }\n        working_directory: ~/work\n      persistent: true\n"
        );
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
        let profile = current_profile!(
            "\nid: base\nresources:\n  job:\n    type: task\n    properties:\n      observe:\n        run: { script: { source: { store: scripts, path: scripts/setup.sh }, helpers: [], interpreter: { executable: /bin/sh, arguments: [] }, arguments: [] } }\n        working_directory: ~/work\n      apply:\n        run: { process: { executable: /bin/install, arguments: [] } }\n        working_directory: ~/work\n      persistent: true\n"
        );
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
            current_profile!("\nid: base\nincludes: [{ id: child, as: named }]\nstages: { deploy: { after: [] } }\nresources: {}\n"),
        );
        fs::write(fixture.root.join("profiles/child.yaml"), format!(
            "schema_version: {CURRENT_MANAGED_GENERATION}\nid: child\nresources:\n  item:\n    type: file\n    properties: {{ kind: file, operation: link, source: {{ store: scripts, path: file }}, target: ~/target }}\n{}",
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
