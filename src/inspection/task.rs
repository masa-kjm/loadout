//! Permission-gated, bounded observations of task processes.

use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    env,
    ffi::OsString,
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

use crate::domain::task::{
    TaskActual, TaskArgument, TaskExecution, TaskInspectionError, TaskObservationSource, TaskRun,
    TaskStdin,
};

const OUTPUT_LIMIT: usize = 64 * 1024;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct OutputPrefix {
    pub(crate) bytes: Vec<u8>,
    pub(crate) truncated: bool,
}

impl OutputPrefix {
    fn empty() -> Self {
        Self {
            bytes: Vec::new(),
            truncated: false,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct TaskObservation {
    pub(crate) actual: TaskActual,
    pub(crate) exit_code: Option<i32>,
    pub(crate) stdout: OutputPrefix,
    pub(crate) stderr: OutputPrefix,
}

pub(crate) type ObservationReporter<'a> =
    dyn FnMut(&str, TaskObservationSource, TaskObservation) + 'a;

impl TaskObservation {
    pub(crate) fn simple(actual: TaskActual) -> Self {
        Self {
            actual,
            exit_code: None,
            stdout: OutputPrefix::empty(),
            stderr: OutputPrefix::empty(),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum PreflightError {
    MissingEnvironment(String),
    MissingPath,
    UnavailableExecutable,
    InvalidWorkingDirectory,
    MissingScript,
    InvalidArgument,
}

#[derive(Clone, Debug)]
pub(crate) struct PreparedObserve {
    executable: PathBuf,
    arguments: Vec<OsString>,
    working_directory: PathBuf,
    physical_working_directory: PathBuf,
    environment: BTreeMap<String, OsString>,
    timeout: Duration,
}

/// An unapproved observe never probes the process or its filesystem inputs.
pub(crate) fn observe(
    execution: &TaskExecution,
    allowed: bool,
    script_root: Option<&Path>,
) -> TaskObservation {
    if !allowed {
        return TaskObservation::simple(TaskActual::Unobserved);
    }
    match prepare(execution, script_root) {
        Ok(prepared) => prepared.launch(execution, script_root),
        Err(_) => TaskObservation::simple(TaskActual::InspectionError(
            TaskInspectionError::Unavailable,
        )),
    }
}

/// Resolves every value that may affect process identity before an operation is recorded.
pub(crate) fn prepare(
    execution: &TaskExecution,
    script_root: Option<&Path>,
) -> Result<PreparedObserve, PreflightError> {
    if execution.stdin != TaskStdin::Closed {
        return Err(PreflightError::InvalidArgument);
    }
    let mut environment = BTreeMap::new();
    for name in &execution.inherit_env {
        let value =
            env::var_os(name).ok_or_else(|| PreflightError::MissingEnvironment(name.clone()))?;
        environment.insert(name.clone(), value);
    }
    prepare_with_environment(execution, script_root, environment)
}

fn prepare_with_environment(
    execution: &TaskExecution,
    script_root: Option<&Path>,
    environment: BTreeMap<String, OsString>,
) -> Result<PreparedObserve, PreflightError> {
    let working_directory = PathBuf::from(&execution.working_directory);
    if !working_directory.is_absolute() || !working_directory.is_dir() {
        return Err(PreflightError::InvalidWorkingDirectory);
    }
    let physical_working_directory = fs::canonicalize(&working_directory)
        .map_err(|_| PreflightError::InvalidWorkingDirectory)?;
    let (program, arguments) = match &execution.run {
        TaskRun::Process(process) => {
            let arguments = process
                .arguments
                .iter()
                .map(literal)
                .collect::<Result<Vec<_>, _>>()?;
            (&process.executable, arguments)
        }
        TaskRun::Shell(shell) => {
            let mut arguments = shell
                .arguments
                .iter()
                .map(OsString::from)
                .collect::<Vec<_>>();
            arguments.push(OsString::from(&shell.command));
            (&shell.executable, arguments)
        }
        TaskRun::Script(script) => {
            let root = script_root.ok_or(PreflightError::MissingScript)?;
            let source = verify_pinned(root, &script.source)?;
            for helper in &script.helpers {
                verify_pinned(root, helper)?;
            }
            let mut arguments = script
                .interpreter
                .arguments
                .iter()
                .map(OsString::from)
                .collect::<Vec<_>>();
            arguments.push(source.into_os_string());
            arguments.extend(
                script
                    .arguments
                    .iter()
                    .map(literal)
                    .collect::<Result<Vec<_>, _>>()?,
            );
            (&script.interpreter.executable, arguments)
        }
    };
    let executable = resolve_executable(program, &environment)?;
    Ok(PreparedObserve {
        executable,
        arguments,
        working_directory,
        physical_working_directory,
        environment,
        timeout: Duration::from_secs(u64::from(execution.timeout_seconds.unwrap_or(15))),
    })
}

fn verify_pinned(
    root: &Path,
    pinned: &crate::domain::task::PinnedTaskFile,
) -> Result<PathBuf, PreflightError> {
    if !root.is_absolute() {
        return Err(PreflightError::MissingScript);
    }
    let relative = Path::new(&pinned.path);
    if relative.is_absolute()
        || relative
            .components()
            .any(|part| !matches!(part, std::path::Component::Normal(_)))
    {
        return Err(PreflightError::MissingScript);
    }
    let path = root.join(relative);
    let mut prefix = PathBuf::new();
    for component in path.components() {
        prefix.push(component.as_os_str());
        if !prefix.is_absolute() {
            continue;
        }
        let metadata = fs::symlink_metadata(&prefix).map_err(|_| PreflightError::MissingScript)?;
        if metadata.file_type().is_symlink() {
            return Err(PreflightError::MissingScript);
        }
        if prefix == path {
            if !metadata.is_file() {
                return Err(PreflightError::MissingScript);
            }
        } else if !metadata.is_dir() {
            return Err(PreflightError::MissingScript);
        }
    }
    let bytes = fs::read(&path).map_err(|_| PreflightError::MissingScript)?;
    let hash = format!("sha256:{:x}", Sha256::digest(&bytes));
    if hash != pinned.hash {
        return Err(PreflightError::MissingScript);
    }
    Ok(path)
}

fn literal(argument: &TaskArgument) -> Result<OsString, PreflightError> {
    match argument {
        TaskArgument::Literal(value) => Ok(OsString::from(value)),
        TaskArgument::ManagedData { .. } => Err(PreflightError::InvalidArgument),
    }
}

fn resolve_executable(
    program: &str,
    environment: &BTreeMap<String, OsString>,
) -> Result<PathBuf, PreflightError> {
    let path = Path::new(program);
    let candidate = if path.is_absolute() {
        path.to_owned()
    } else {
        if path.components().count() != 1 || path.as_os_str().is_empty() {
            return Err(PreflightError::UnavailableExecutable);
        }
        let search = environment.get("PATH").ok_or(PreflightError::MissingPath)?;
        env::split_paths(search)
            .filter(|directory| directory.is_absolute())
            .map(|directory| directory.join(program))
            .find(|candidate| candidate.is_file())
            .ok_or(PreflightError::UnavailableExecutable)?
    };
    let metadata = fs::metadata(&candidate).map_err(|_| PreflightError::UnavailableExecutable)?;
    if !metadata.is_file() {
        return Err(PreflightError::UnavailableExecutable);
    }
    crate::filesystem::canonical_task_executable(&candidate)
        .map_err(|_| PreflightError::UnavailableExecutable)
}

impl PreparedObserve {
    /// Rechecks the executable and inherited values immediately before launch.
    pub(crate) fn launch(
        &self,
        execution: &TaskExecution,
        script_root: Option<&Path>,
    ) -> TaskObservation {
        let Ok(fresh) = prepare(execution, script_root) else {
            return TaskObservation::simple(TaskActual::InspectionError(
                TaskInspectionError::Unavailable,
            ));
        };
        self.launch_rechecked(fresh)
    }

    fn launch_rechecked(&self, fresh: PreparedObserve) -> TaskObservation {
        if self.executable != fresh.executable
            || self.environment != fresh.environment
            || self.arguments != fresh.arguments
            || self.working_directory != fresh.working_directory
            || self.physical_working_directory != fresh.physical_working_directory
        {
            return TaskObservation::simple(TaskActual::InspectionError(
                TaskInspectionError::Unavailable,
            ));
        }
        let mut command = Command::new(&self.executable);
        command
            .args(&self.arguments)
            .current_dir(&self.working_directory)
            .env_clear()
            .envs(&self.environment)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        let Ok(mut child) = command.spawn() else {
            return TaskObservation::simple(TaskActual::InspectionError(
                TaskInspectionError::Unavailable,
            ));
        };
        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");
        let stdout_prefix = Arc::new(Mutex::new(OutputPrefix::empty()));
        let stderr_prefix = Arc::new(Mutex::new(OutputPrefix::empty()));
        let stdout_copy = Arc::clone(&stdout_prefix);
        let stderr_copy = Arc::clone(&stderr_prefix);
        let stdout_reader = thread::spawn(move || drain(stdout, stdout_copy));
        let stderr_reader = thread::spawn(move || drain(stderr, stderr_copy));
        let deadline = Instant::now() + self.timeout;
        let (mut actual, mut exit_code) = loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    let code = status.code();
                    let actual = match code {
                        Some(0) => TaskActual::Satisfied,
                        Some(1) => TaskActual::Unsatisfied,
                        Some(2) => TaskActual::InspectionError(TaskInspectionError::Conflict),
                        _ => TaskActual::InspectionError(TaskInspectionError::CommandError),
                    };
                    break (actual, code);
                }
                Ok(None) if Instant::now() >= deadline => {
                    terminate_group(&mut child);
                    let _ = child.wait();
                    break (
                        TaskActual::InspectionError(TaskInspectionError::Timeout),
                        None,
                    );
                }
                Ok(None) => thread::sleep(Duration::from_millis(10)),
                Err(_) => {
                    terminate_group(&mut child);
                    let _ = child.wait();
                    break (
                        TaskActual::InspectionError(TaskInspectionError::Unavailable),
                        None,
                    );
                }
            }
        };
        let output_deadline = if actual == TaskActual::InspectionError(TaskInspectionError::Timeout)
        {
            Instant::now() + Duration::from_millis(100)
        } else {
            deadline
        };
        while (!stdout_reader.is_finished() || !stderr_reader.is_finished())
            && Instant::now() < output_deadline
        {
            thread::sleep(Duration::from_millis(5));
        }
        if !stdout_reader.is_finished() || !stderr_reader.is_finished() {
            terminate_group(&mut child);
            actual = TaskActual::InspectionError(TaskInspectionError::Timeout);
            exit_code = None;
            let grace = Instant::now() + Duration::from_millis(100);
            while (!stdout_reader.is_finished() || !stderr_reader.is_finished())
                && Instant::now() < grace
            {
                thread::sleep(Duration::from_millis(5));
            }
        }
        if stdout_reader.is_finished() {
            let _ = stdout_reader.join();
        }
        if stderr_reader.is_finished() {
            let _ = stderr_reader.join();
        }
        let stdout = stdout_prefix.lock().expect("output lock").clone();
        let stderr = stderr_prefix.lock().expect("output lock").clone();
        TaskObservation {
            actual,
            exit_code,
            stdout,
            stderr,
        }
    }
}

fn terminate_group(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        if let Ok(group) = i32::try_from(child.id()) {
            // SAFETY: the child was placed into a new process group at spawn.
            unsafe {
                libc::kill(-group, libc::SIGKILL);
            }
        }
    }
    let _ = child.kill();
}

fn drain(mut reader: impl Read, prefix: Arc<Mutex<OutputPrefix>>) {
    let mut buffer = [0u8; 8192];
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => {
                let mut prefix = prefix.lock().expect("output lock");
                let remaining = OUTPUT_LIMIT.saturating_sub(prefix.bytes.len());
                prefix
                    .bytes
                    .extend_from_slice(&buffer[..count.min(remaining)]);
                prefix.truncated |= count > remaining;
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::domain::task::{
        PinnedTaskFile, TaskInterpreter, TaskProcess, TaskScript, TaskShell,
    };
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let path = env::temp_dir().join(format!(
                "loadout-task-observe-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn shell(&self, script: &str) -> TaskExecution {
            TaskExecution {
                run: TaskRun::Process(TaskProcess {
                    executable: "/bin/sh".into(),
                    arguments: vec![
                        TaskArgument::Literal("-c".into()),
                        TaskArgument::Literal(script.into()),
                    ],
                }),
                working_directory: self.0.to_string_lossy().into_owned(),
                inherit_env: Vec::new(),
                stdin: TaskStdin::Closed,
                timeout_seconds: Some(1),
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[test]
    fn permission_and_exit_status_are_typed_without_stderr_inference() {
        let fixture = Fixture::new();
        let blocked = fixture.shell("touch should-not-exist");
        assert_eq!(
            observe(&blocked, false, None).actual,
            TaskActual::Unobserved
        );
        assert!(!fixture.0.join("should-not-exist").exists());
        for (exit, expected) in [
            (0, TaskActual::Satisfied),
            (1, TaskActual::Unsatisfied),
            (
                2,
                TaskActual::InspectionError(TaskInspectionError::Conflict),
            ),
            (
                3,
                TaskActual::InspectionError(TaskInspectionError::CommandError),
            ),
        ] {
            let execution = fixture.shell(&format!("printf conflict >&2; exit {exit}"));
            let result = observe(&execution, true, None);
            assert_eq!(result.actual, expected);
            assert_eq!(result.exit_code, Some(exit));
            assert_eq!(result.stderr.bytes, b"conflict");
        }
        let unavailable = fixture.shell("exit 0");
        let mut unavailable = unavailable;
        unavailable.run = TaskRun::Process(TaskProcess {
            executable: "/no-such-loadout-executable".into(),
            arguments: Vec::new(),
        });
        assert_eq!(
            observe(&unavailable, true, None).actual,
            TaskActual::InspectionError(TaskInspectionError::Unavailable)
        );
        assert_eq!(
            observe(&fixture.shell("exec /bin/sleep 3"), true, None).actual,
            TaskActual::InspectionError(TaskInspectionError::Timeout)
        );
    }

    #[test]
    fn output_is_drained_and_bounded_on_both_streams() {
        let fixture = Fixture::new();
        let mut execution = fixture
            .shell("i=0; while [ $i -lt 70000 ]; do printf x; printf y >&2; i=$((i+1)); done");
        execution.timeout_seconds = Some(15);
        let result = observe(&execution, true, None);
        assert_eq!(result.actual, TaskActual::Satisfied);
        assert_eq!(result.stdout.bytes.len(), OUTPUT_LIMIT);
        assert_eq!(result.stderr.bytes.len(), OUTPUT_LIMIT);
        assert!(result.stdout.truncated && result.stderr.truncated);
    }

    #[test]
    fn arguments_environment_stdin_and_working_directory_are_exact() {
        let fixture = Fixture::new();
        let mut execution = fixture.shell("printf '%s|%s|%s|' \"$1\" \"$2\" \"$PWD\"; if read value; then printf open; else printf closed; fi");
        if let TaskRun::Process(process) = &mut execution.run {
            process.arguments.extend([
                TaskArgument::Literal("shell-name".into()),
                TaskArgument::Literal("a b".into()),
                TaskArgument::Literal("$HOME*".into()),
            ]);
        }
        let result = observe(&execution, true, None);
        assert_eq!(result.actual, TaskActual::Satisfied);
        assert_eq!(
            String::from_utf8(result.stdout.bytes).unwrap(),
            format!("a b|$HOME*|{}|closed", fixture.0.display())
        );
        let mut missing = fixture.shell("exit 0");
        missing
            .inherit_env
            .push("LOADOUT_TEST_VARIABLE_THAT_DOES_NOT_EXIST".into());
        assert!(matches!(
            prepare(&missing, None),
            Err(PreflightError::MissingEnvironment(_))
        ));
        let mut bare = fixture.shell("exit 0");
        if let TaskRun::Process(process) = &mut bare.run {
            process.executable = "sh".into();
        }
        assert!(matches!(
            prepare(&bare, None),
            Err(PreflightError::MissingPath)
        ));
        bare.inherit_env.push("PATH".into());
        let prepared = prepare(&bare, None).unwrap();
        assert_eq!(prepared.launch(&bare, None).actual, TaskActual::Satisfied);
        let changed = TaskExecution {
            inherit_env: Vec::new(),
            ..bare
        };
        assert_eq!(
            prepared.launch(&changed, None).actual,
            TaskActual::InspectionError(TaskInspectionError::Unavailable)
        );
    }

    #[test]
    fn shell_command_is_one_argument() {
        let fixture = Fixture::new();
        let mut execution = fixture.shell("unused");
        execution.run = TaskRun::Shell(TaskShell {
            executable: "/bin/sh".into(),
            arguments: vec!["-c".into()],
            command: "printf 'hello world'".into(),
        });
        assert_eq!(observe(&execution, true, None).stdout.bytes, b"hello world");
    }

    #[test]
    fn child_receives_only_named_environment_variables() {
        let fixture = Fixture::new();
        let mut execution = fixture.shell("unused");
        execution.run = TaskRun::Process(TaskProcess {
            executable: "/usr/bin/env".into(),
            arguments: Vec::new(),
        });
        assert_eq!(observe(&execution, true, None).stdout.bytes, b"");
        let Some(path) = env::var_os("PATH") else {
            return;
        };
        execution.inherit_env.push("PATH".into());
        let result = observe(&execution, true, None);
        assert_eq!(result.actual, TaskActual::Satisfied);
        assert_eq!(
            result.stdout.bytes,
            [b"PATH=".as_slice(), path.as_encoded_bytes(), b"\n"].concat()
        );
    }

    #[test]
    fn explicit_path_resolution_detects_changed_destination() {
        let fixture = Fixture::new();
        let one = fixture.0.join("one");
        let two = fixture.0.join("two");
        fs::create_dir(&one).unwrap();
        fs::create_dir(&two).unwrap();
        std::os::unix::fs::symlink("/usr/bin/true", one.join("check")).unwrap();
        std::os::unix::fs::symlink("/usr/bin/false", two.join("check")).unwrap();
        let first = BTreeMap::from([("PATH".into(), one.clone().into_os_string())]);
        let second = BTreeMap::from([("PATH".into(), two.clone().into_os_string())]);
        let before = resolve_executable("check", &first).unwrap();
        let after = resolve_executable("check", &second).unwrap();
        assert_ne!(before, after);
        assert!(matches!(
            resolve_executable("check", &BTreeMap::new()),
            Err(PreflightError::MissingPath)
        ));
        let mut execution = fixture.shell("unused");
        execution.run = TaskRun::Process(TaskProcess {
            executable: "check".into(),
            arguments: Vec::new(),
        });
        execution.inherit_env.push("PATH".into());
        let initial = prepare_with_environment(&execution, None, first.clone()).unwrap();
        fs::remove_file(one.join("check")).unwrap();
        std::os::unix::fs::symlink("/usr/bin/false", one.join("check")).unwrap();
        let changed = prepare_with_environment(&execution, None, first).unwrap();
        assert_eq!(
            initial.launch_rechecked(changed).actual,
            TaskActual::InspectionError(TaskInspectionError::Unavailable)
        );
    }

    #[test]
    fn script_source_and_helpers_are_pinned_and_rechecked() {
        let fixture = Fixture::new();
        let role = fixture.0.join("files/observe");
        fs::create_dir_all(&role).unwrap();
        let source = role.join("script.sh");
        let helper = role.join("helper.txt");
        fs::write(&source, "printf script-result").unwrap();
        fs::write(&helper, "helper").unwrap();
        let pinned = |name: &str, bytes: &[u8]| PinnedTaskFile {
            path: name.into(),
            hash: format!("sha256:{:x}", Sha256::digest(bytes)),
        };
        let mut execution = fixture.shell("unused");
        execution.run = TaskRun::Script(TaskScript {
            source: pinned("script.sh", b"printf script-result"),
            helpers: vec![pinned("helper.txt", b"helper")],
            interpreter: TaskInterpreter {
                executable: "/bin/sh".into(),
                arguments: Vec::new(),
            },
            arguments: Vec::new(),
        });
        let prepared = prepare(&execution, Some(&role)).unwrap();
        assert_eq!(
            prepared.launch(&execution, Some(&role)).stdout.bytes,
            b"script-result"
        );
        fs::write(&helper, "changed").unwrap();
        assert_eq!(
            prepared.launch(&execution, Some(&role)).actual,
            TaskActual::InspectionError(TaskInspectionError::Unavailable)
        );
        fs::write(&helper, "helper").unwrap();
        fs::remove_file(&helper).unwrap();
        std::os::unix::fs::symlink(&source, &helper).unwrap();
        assert!(matches!(
            prepare(&execution, Some(&role)),
            Err(PreflightError::MissingScript)
        ));
        assert!(matches!(
            prepare(&execution, Some(Path::new("relative/files/observe"))),
            Err(PreflightError::MissingScript)
        ));
    }

    #[test]
    fn working_directory_replacement_and_inherited_pipe_do_not_bypass_bounds() {
        let fixture = Fixture::new();
        let first = fixture.0.join("first");
        let second = fixture.0.join("second");
        fs::create_dir(&first).unwrap();
        fs::create_dir(&second).unwrap();
        let mut execution = fixture.shell("printf unsafe");
        execution.working_directory = first.to_string_lossy().into_owned();
        let prepared = prepare(&execution, None).unwrap();
        let moved = fixture.0.join("moved");
        fs::rename(&first, &moved).unwrap();
        std::os::unix::fs::symlink(&second, &first).unwrap();
        assert_eq!(
            prepared.launch(&execution, None).actual,
            TaskActual::InspectionError(TaskInspectionError::Unavailable)
        );
        let background = fixture.shell("(/bin/sleep 3) & exit 0");
        let start = Instant::now();
        let result = observe(&background, true, None);
        assert_eq!(
            result.actual,
            TaskActual::InspectionError(TaskInspectionError::Timeout)
        );
        assert!(start.elapsed() < Duration::from_secs(2));
    }
}
