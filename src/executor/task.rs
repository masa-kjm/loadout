//! Preflight, launch, and bounded verification for task apply and remove processes.

use std::{
    collections::BTreeMap,
    env,
    ffi::OsString,
    fs,
    io::{self, Read},
    path::{Component, Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::domain::task::{
    PinnedTaskFile, TaskArgument, TaskCaptureField, TaskCaptureSource, TaskCaptureType,
    TaskExecution, TaskRun, TaskStdin,
};

const OUTPUT_LIMIT: usize = 64 * 1024;
const CAPTURE_LIMIT: usize = 16 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TaskRole {
    Observe,
    Apply,
    Remove,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum TaskPreflightError {
    MissingEnvironment(String),
    MissingPath,
    UnavailableExecutable,
    InvalidWorkingDirectory,
    MissingScript,
    InvalidArgument,
    MissingManagedData(String),
    InvalidManagedData(String),
    InvalidCaptureDeclaration,
    ChangedBeforeLaunch,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct TaskOutputPrefix {
    pub(crate) bytes: Vec<u8>,
    pub(crate) truncated: bool,
}

impl TaskOutputPrefix {
    fn empty() -> Self {
        Self {
            bytes: Vec::new(),
            truncated: false,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct TaskOutput {
    pub(crate) stdout: TaskOutputPrefix,
    pub(crate) stderr: TaskOutputPrefix,
}

impl TaskOutput {
    fn empty() -> Self {
        Self {
            stdout: TaskOutputPrefix::empty(),
            stderr: TaskOutputPrefix::empty(),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum TaskRunOutcome {
    Success {
        output: TaskOutput,
        managed_data: BTreeMap<String, Value>,
    },
    Nonzero {
        exit_code: Option<i32>,
        output: TaskOutput,
    },
    Timeout {
        output: TaskOutput,
    },
    Unavailable {
        output: TaskOutput,
    },
    InvalidCapture {
        output: TaskOutput,
        error: TaskCaptureError,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum TaskCaptureError {
    Oversized,
    InvalidJsonObject,
    MissingField(String),
    WrongType(String),
    StringTooLong(String),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct PreparedTask {
    execution: TaskExecution,
    executable: PathBuf,
    arguments: Vec<OsString>,
    working_directory: PathBuf,
    physical_working_directory: PathBuf,
    environment: BTreeMap<String, OsString>,
    stdin: TaskStdin,
    timeout: Option<Duration>,
    capture: Option<BTreeMap<String, TaskCaptureField>>,
    role: TaskRole,
}

/// A token returned only after all launch inputs match the earlier preflight.
pub(crate) struct RecheckedTask(PreparedTask);

/// Resolve all process inputs before recording an operation.
pub(crate) fn preflight(
    execution: &TaskExecution,
    role: TaskRole,
    script_root: Option<&Path>,
    managed_data: Option<&BTreeMap<String, Value>>,
    capture: Option<&BTreeMap<String, TaskCaptureField>>,
) -> Result<PreparedTask, TaskPreflightError> {
    prepare(execution, role, script_root, managed_data, capture, false)
}

/// Resolve an update runner for preview without materializing the pinned script bundle.
pub(crate) fn preview_update(
    execution: &TaskExecution,
) -> Result<PreparedTask, TaskPreflightError> {
    prepare(execution, TaskRole::Apply, None, None, None, true)
}

fn prepare(
    execution: &TaskExecution,
    role: TaskRole,
    script_root: Option<&Path>,
    managed_data: Option<&BTreeMap<String, Value>>,
    capture: Option<&BTreeMap<String, TaskCaptureField>>,
    preview_script: bool,
) -> Result<PreparedTask, TaskPreflightError> {
    if role == TaskRole::Remove && capture.is_some() {
        return Err(TaskPreflightError::InvalidCaptureDeclaration);
    }
    validate_capture(capture)?;
    if execution
        .timeout_seconds
        .is_some_and(|seconds| !(1..=86_400).contains(&seconds))
    {
        return Err(TaskPreflightError::InvalidArgument);
    }
    let mut environment = BTreeMap::new();
    for name in &execution.inherit_env {
        if name.is_empty() || name.contains(['=', '\0']) {
            return Err(TaskPreflightError::InvalidArgument);
        }
        let value = env::var_os(name)
            .ok_or_else(|| TaskPreflightError::MissingEnvironment(name.clone()))?;
        if environment.insert(name.clone(), value).is_some() {
            return Err(TaskPreflightError::InvalidArgument);
        }
    }
    let working_directory = PathBuf::from(&execution.working_directory);
    if !working_directory.is_absolute() || !working_directory.is_dir() {
        return Err(TaskPreflightError::InvalidWorkingDirectory);
    }
    let physical_working_directory = fs::canonicalize(&working_directory)
        .map_err(|_| TaskPreflightError::InvalidWorkingDirectory)?;
    let (program, arguments) = match &execution.run {
        TaskRun::Process(process) => {
            let arguments = process
                .arguments
                .iter()
                .map(|argument| resolve_argument(argument, role, managed_data))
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
            let script_argument = if preview_script {
                OsString::from(format!("<update-bundle>/{}", script.source.path))
            } else {
                let root = script_root.ok_or(TaskPreflightError::MissingScript)?;
                let source = verify_pinned(root, &script.source)?;
                for helper in &script.helpers {
                    verify_pinned(root, helper)?;
                }
                crate::filesystem::task_script_argument(source)
                    .map_err(|_| TaskPreflightError::MissingScript)?
            };
            let mut arguments = script
                .interpreter
                .arguments
                .iter()
                .map(OsString::from)
                .collect::<Vec<_>>();
            arguments.push(script_argument);
            arguments.extend(
                script
                    .arguments
                    .iter()
                    .map(|argument| resolve_argument(argument, role, managed_data))
                    .collect::<Result<Vec<_>, _>>()?,
            );
            (&script.interpreter.executable, arguments)
        }
    };
    if program.contains('\0')
        || execution.working_directory.contains('\0')
        || arguments
            .iter()
            .any(|argument| argument.to_string_lossy().contains('\0'))
    {
        return Err(TaskPreflightError::InvalidArgument);
    }
    let executable = resolve_executable(program, &environment)?;
    Ok(PreparedTask {
        execution: execution.clone(),
        executable,
        arguments,
        working_directory,
        physical_working_directory,
        environment,
        stdin: execution.stdin,
        timeout: execution
            .timeout_seconds
            .map(|seconds| Duration::from_secs(u64::from(seconds))),
        capture: capture.cloned(),
        role,
    })
}

impl PreparedTask {
    pub(crate) fn command(&self) -> Result<String, serde_json::Error> {
        let arguments = std::iter::once(self.executable.to_string_lossy())
            .chain(
                self.arguments
                    .iter()
                    .map(|argument| argument.to_string_lossy()),
            )
            .collect::<Vec<_>>();
        serde_json::to_string(&arguments)
    }

    /// Re-resolve external inputs immediately before the durable launch-attempt marker.
    pub(crate) fn recheck(
        &self,
        execution: &TaskExecution,
        script_root: Option<&Path>,
        managed_data: Option<&BTreeMap<String, Value>>,
        capture: Option<&BTreeMap<String, TaskCaptureField>>,
    ) -> Result<RecheckedTask, TaskPreflightError> {
        if execution != &self.execution {
            return Err(TaskPreflightError::ChangedBeforeLaunch);
        }
        let fresh = preflight(execution, self.role, script_root, managed_data, capture)?;
        if &fresh != self {
            return Err(TaskPreflightError::ChangedBeforeLaunch);
        }
        Ok(RecheckedTask(fresh))
    }

    /// Compares against preflight while permitting the verified script path to move from staging.
    pub(crate) fn recheck_published_artifact(
        &self,
        execution: &TaskExecution,
        script_root: &Path,
        managed_data: Option<&BTreeMap<String, Value>>,
        capture: Option<&BTreeMap<String, TaskCaptureField>>,
    ) -> Result<RecheckedTask, TaskPreflightError> {
        let TaskRun::Script(script) = &self.execution.run else {
            return self.recheck(execution, Some(script_root), managed_data, capture);
        };
        let mut expected = self.clone();
        let source = verify_pinned(script_root, &script.source)?;
        expected.arguments[script.interpreter.arguments.len()] =
            crate::filesystem::task_script_argument(source)
                .map_err(|_| TaskPreflightError::MissingScript)?;
        expected.recheck(execution, Some(script_root), managed_data, capture)
    }
}

impl RecheckedTask {
    /// Call only after the launch-attempt marker has been durably published.
    pub(crate) fn launch(self) -> TaskRunOutcome {
        let prepared = self.0;
        let mut command = Command::new(&prepared.executable);
        command
            .args(&prepared.arguments)
            .current_dir(&prepared.working_directory)
            .env_clear()
            .envs(&prepared.environment)
            .stdin(match prepared.stdin {
                TaskStdin::Closed => Stdio::null(),
                TaskStdin::Inherit => Stdio::inherit(),
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        let Ok(mut child) = command.spawn() else {
            return TaskRunOutcome::Unavailable {
                output: TaskOutput::empty(),
            };
        };
        let stdout_prefix = Arc::new(Mutex::new(TaskOutputPrefix::empty()));
        let stderr_prefix = Arc::new(Mutex::new(TaskOutputPrefix::empty()));
        let stdout_copy = Arc::clone(&stdout_prefix);
        let stderr_copy = Arc::clone(&stderr_prefix);
        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");
        let stdout_reader = thread::spawn(move || drain(stdout, stdout_copy));
        let stderr_reader = thread::spawn(move || drain(stderr, stderr_copy));
        let deadline = prepared.timeout.map(|duration| Instant::now() + duration);
        let result = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Some(status.code()),
                Ok(None) if deadline.is_some_and(|end| Instant::now() >= end) => {
                    terminate_group(&mut child);
                    let _ = child.wait();
                    break None;
                }
                Ok(None) => thread::sleep(Duration::from_millis(10)),
                Err(_) => {
                    terminate_group(&mut child);
                    let _ = child.wait();
                    let (output, _) = finish_output(
                        stdout_reader,
                        stderr_reader,
                        stdout_prefix,
                        stderr_prefix,
                        Some(Instant::now() + Duration::from_millis(100)),
                    );
                    return TaskRunOutcome::Unavailable { output };
                }
            }
        };
        let timed_out = result.is_none();
        let (output, drained) = finish_output(
            stdout_reader,
            stderr_reader,
            stdout_prefix,
            stderr_prefix,
            if timed_out {
                Some(Instant::now() + Duration::from_millis(100))
            } else {
                deadline
            },
        );
        if timed_out || !drained {
            if !drained {
                terminate_group(&mut child);
            }
            return TaskRunOutcome::Timeout { output };
        }
        let exit_code = result.expect("completed status");
        if exit_code != Some(0) {
            return TaskRunOutcome::Nonzero { exit_code, output };
        }
        let managed_data = match capture_values(prepared.capture.as_ref(), &output.stdout) {
            Ok(values) => values,
            Err(error) => return TaskRunOutcome::InvalidCapture { output, error },
        };
        TaskRunOutcome::Success {
            output,
            managed_data,
        }
    }
}

fn resolve_argument(
    argument: &TaskArgument,
    role: TaskRole,
    managed_data: Option<&BTreeMap<String, Value>>,
) -> Result<OsString, TaskPreflightError> {
    match argument {
        TaskArgument::Literal(value) => Ok(OsString::from(value)),
        TaskArgument::ManagedData { managed_data: key } if role == TaskRole::Remove => {
            let value = managed_data
                .and_then(|values| values.get(key))
                .ok_or_else(|| TaskPreflightError::MissingManagedData(key.clone()))?;
            let value = value
                .as_str()
                .ok_or_else(|| TaskPreflightError::InvalidManagedData(key.clone()))?;
            Ok(OsString::from(value))
        }
        TaskArgument::ManagedData { .. } => Err(TaskPreflightError::InvalidArgument),
    }
}

fn validate_capture(
    capture: Option<&BTreeMap<String, TaskCaptureField>>,
) -> Result<(), TaskPreflightError> {
    let Some(capture) = capture else {
        return Ok(());
    };
    if capture.len() > 16 {
        return Err(TaskPreflightError::InvalidCaptureDeclaration);
    }
    for field in capture.values() {
        if field.source != TaskCaptureSource::StdoutJson || field.secret {
            return Err(TaskPreflightError::InvalidCaptureDeclaration);
        }
        if !field.pointer.is_empty() && !field.pointer.starts_with('/') {
            return Err(TaskPreflightError::InvalidCaptureDeclaration);
        }
        if !field.pointer.is_empty()
            && field.pointer.split('/').skip(1).any(|part| {
                let mut chars = part.chars();
                while let Some(character) = chars.next() {
                    if character == '~' && !matches!(chars.next(), Some('0' | '1')) {
                        return true;
                    }
                }
                false
            })
        {
            return Err(TaskPreflightError::InvalidCaptureDeclaration);
        }
        match field.value_type {
            TaskCaptureType::String if !matches!(field.max_bytes, Some(1..=1024)) => {
                return Err(TaskPreflightError::InvalidCaptureDeclaration);
            }
            TaskCaptureType::Integer | TaskCaptureType::Boolean if field.max_bytes.is_some() => {
                return Err(TaskPreflightError::InvalidCaptureDeclaration);
            }
            _ => {}
        }
    }
    Ok(())
}

fn capture_values(
    capture: Option<&BTreeMap<String, TaskCaptureField>>,
    stdout: &TaskOutputPrefix,
) -> Result<BTreeMap<String, Value>, TaskCaptureError> {
    let Some(capture) = capture else {
        return Ok(BTreeMap::new());
    };
    if stdout.truncated || stdout.bytes.len() > CAPTURE_LIMIT {
        return Err(TaskCaptureError::Oversized);
    }
    let object: Value =
        serde_json::from_slice(&stdout.bytes).map_err(|_| TaskCaptureError::InvalidJsonObject)?;
    if !object.is_object() {
        return Err(TaskCaptureError::InvalidJsonObject);
    }
    let mut values = BTreeMap::new();
    for (name, field) in capture {
        let value = object
            .pointer(&field.pointer)
            .ok_or_else(|| TaskCaptureError::MissingField(name.clone()))?;
        let valid = match field.value_type {
            TaskCaptureType::String => value.as_str().is_some(),
            TaskCaptureType::Integer => value.as_i64().is_some(),
            TaskCaptureType::Boolean => value.as_bool().is_some(),
        };
        if !valid {
            return Err(TaskCaptureError::WrongType(name.clone()));
        }
        if let (TaskCaptureType::String, Some(limit)) = (field.value_type, field.max_bytes)
            && value.as_str().expect("string type checked").len() > limit as usize
        {
            return Err(TaskCaptureError::StringTooLong(name.clone()));
        }
        values.insert(name.clone(), value.clone());
    }
    Ok(values)
}

pub(crate) fn verify_pinned(
    root: &Path,
    pinned: &PinnedTaskFile,
) -> Result<PathBuf, TaskPreflightError> {
    if !root.is_absolute() {
        return Err(TaskPreflightError::MissingScript);
    }
    let relative = Path::new(&pinned.path);
    if relative.is_absolute()
        || relative
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
    {
        return Err(TaskPreflightError::MissingScript);
    }
    let path = root.join(relative);
    crate::filesystem::verify_task_script_path(&path)
        .map_err(|_| TaskPreflightError::MissingScript)?;
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let mut file = options
        .open(&path)
        .map_err(|_| TaskPreflightError::MissingScript)?;
    let identity = crate::filesystem::EntryIdentity::from_file(&file)
        .map_err(|_| TaskPreflightError::MissingScript)?;
    if !file.metadata().is_ok_and(|metadata| metadata.is_file()) || !identity.matches_path(&path) {
        return Err(TaskPreflightError::MissingScript);
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|_| TaskPreflightError::MissingScript)?;
    if !identity.matches_path(&path) {
        return Err(TaskPreflightError::MissingScript);
    }
    if format!("sha256:{:x}", Sha256::digest(&bytes)) != pinned.hash {
        return Err(TaskPreflightError::MissingScript);
    }
    Ok(path)
}

fn resolve_executable(
    program: &str,
    environment: &BTreeMap<String, OsString>,
) -> Result<PathBuf, TaskPreflightError> {
    let path = Path::new(program);
    let candidate = if path.is_absolute() {
        path.to_owned()
    } else {
        if path.components().count() != 1 || path.as_os_str().is_empty() {
            return Err(TaskPreflightError::UnavailableExecutable);
        }
        let search = environment
            .get("PATH")
            .ok_or(TaskPreflightError::MissingPath)?;
        env::split_paths(search)
            .filter(|directory| directory.is_absolute())
            .map(|directory| directory.join(program))
            .find(|candidate| is_executable(candidate))
            .ok_or(TaskPreflightError::UnavailableExecutable)?
    };
    let metadata =
        fs::metadata(&candidate).map_err(|_| TaskPreflightError::UnavailableExecutable)?;
    if !metadata.is_file() || !is_executable(&candidate) {
        return Err(TaskPreflightError::UnavailableExecutable);
    }
    crate::filesystem::canonical_task_executable(&candidate)
        .map_err(|_| TaskPreflightError::UnavailableExecutable)
}

fn is_executable(path: &Path) -> bool {
    let Ok(metadata) = fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        metadata.is_file()
    }
}

fn terminate_group(child: &mut Child) {
    #[cfg(unix)]
    if let Ok(group) = i32::try_from(child.id()) {
        // SAFETY: the child was placed in its own process group at spawn.
        unsafe { libc::kill(-group, libc::SIGKILL) };
    }
    let _ = child.kill();
}

fn drain(mut reader: impl Read, prefix: Arc<Mutex<TaskOutputPrefix>>) {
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

fn finish_output(
    stdout_reader: thread::JoinHandle<()>,
    stderr_reader: thread::JoinHandle<()>,
    stdout_prefix: Arc<Mutex<TaskOutputPrefix>>,
    stderr_prefix: Arc<Mutex<TaskOutputPrefix>>,
    deadline: Option<Instant>,
) -> (TaskOutput, bool) {
    while (!stdout_reader.is_finished() || !stderr_reader.is_finished())
        && deadline.is_none_or(|end| Instant::now() < end)
    {
        thread::sleep(Duration::from_millis(5));
    }
    let drained = stdout_reader.is_finished() && stderr_reader.is_finished();
    if stdout_reader.is_finished() {
        let _ = stdout_reader.join();
    }
    if stderr_reader.is_finished() {
        let _ = stderr_reader.join();
    }
    let stdout = stdout_prefix.lock().expect("output lock").clone();
    let stderr = stderr_prefix.lock().expect("output lock").clone();
    (TaskOutput { stdout, stderr }, drained)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::domain::task::{TaskInterpreter, TaskProcess, TaskScript, TaskShell};
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let path = env::temp_dir().join(format!(
                "loadout-task-executor-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn process(&self, executable: &str, arguments: Vec<TaskArgument>) -> TaskExecution {
            TaskExecution {
                run: TaskRun::Process(TaskProcess {
                    executable: executable.into(),
                    arguments,
                }),
                working_directory: self.0.to_string_lossy().into_owned(),
                inherit_env: Vec::new(),
                stdin: TaskStdin::Closed,
                timeout_seconds: None,
            }
        }

        fn run(
            &self,
            execution: &TaskExecution,
            role: TaskRole,
            managed_data: Option<&BTreeMap<String, Value>>,
            capture: Option<&BTreeMap<String, TaskCaptureField>>,
        ) -> TaskRunOutcome {
            preflight(execution, role, None, managed_data, capture)
                .unwrap()
                .recheck(execution, None, managed_data, capture)
                .unwrap()
                .launch()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    fn literal(value: &str) -> TaskArgument {
        TaskArgument::Literal(value.into())
    }

    fn string_capture(pointer: &str, max_bytes: u32) -> BTreeMap<String, TaskCaptureField> {
        BTreeMap::from([(
            "token".into(),
            TaskCaptureField {
                source: TaskCaptureSource::StdoutJson,
                pointer: pointer.into(),
                value_type: TaskCaptureType::String,
                secret: false,
                max_bytes: Some(max_bytes),
            },
        )])
    }

    #[test]
    fn process_preserves_argv_cwd_and_only_explicit_environment() {
        let fixture = Fixture::new();
        let script = "printf '%s|%s|%s|%s' \"$#\" \"$1\" \"$PWD\" \"${HOME-unset}\"";
        let mut execution = fixture.process(
            "/bin/sh",
            vec![
                literal("-c"),
                literal(script),
                literal("sh"),
                literal("a b"),
            ],
        );
        // Only PATH is inherited here; the shell must not receive ambient HOME.
        execution.inherit_env = vec!["PATH".into()];
        let result = fixture.run(&execution, TaskRole::Apply, None, None);
        let TaskRunOutcome::Success { output, .. } = result else {
            panic!("unexpected outcome: {result:?}")
        };
        assert_eq!(
            output.stdout.bytes,
            format!("1|a b|{}|unset", fixture.0.display()).as_bytes()
        );
        execution.inherit_env = vec!["LOADOUT_TASK_TEST_UNSET_7B4F9D".into()];
        assert!(matches!(
            preflight(&execution, TaskRole::Apply, None, None, None),
            Err(TaskPreflightError::MissingEnvironment(_))
        ));
    }

    #[test]
    fn stdin_closed_and_inherited_are_distinct() {
        let fixture = Fixture::new();
        let closed = fixture.process("/bin/cat", Vec::new());
        assert!(matches!(
            fixture.run(&closed, TaskRole::Apply, None, None),
            TaskRunOutcome::Success { output, .. } if output.stdout.bytes.is_empty()
        ));
        let input = fixture.0.join("input");
        fs::write(&input, b"inherited input").unwrap();
        let output = Command::new(env::current_exe().unwrap())
            .args([
                "--exact",
                "executor::task::tests::child_stdin_inherit_helper",
                "--nocapture",
            ])
            .env("LOADOUT_TASK_STDIN_HELPER", "1")
            .stdin(fs::File::open(input).unwrap())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
    }

    #[test]
    fn child_stdin_inherit_helper() {
        if env::var_os("LOADOUT_TASK_STDIN_HELPER").is_none() {
            return;
        }
        let fixture = Fixture::new();
        let mut execution = fixture.process("/bin/cat", Vec::new());
        execution.stdin = TaskStdin::Inherit;
        assert!(matches!(
            fixture.run(&execution, TaskRole::Apply, None, None),
            TaskRunOutcome::Success { output, .. } if output.stdout.bytes == b"inherited input"
        ));
    }

    #[test]
    fn executable_path_and_recheck_are_explicit() {
        let fixture = Fixture::new();
        let execution = fixture.process("sh", vec![literal("-c"), literal("printf ok")]);
        assert_eq!(
            preflight(&execution, TaskRole::Apply, None, None, None).unwrap_err(),
            TaskPreflightError::MissingPath
        );
        let mut with_path = execution.clone();
        with_path.inherit_env = vec!["PATH".into()];
        let prepared = preflight(&with_path, TaskRole::Apply, None, None, None).unwrap();
        let mut changed = with_path.clone();
        changed.run = TaskRun::Process(TaskProcess {
            executable: "/bin/true".into(),
            arguments: Vec::new(),
        });
        assert!(matches!(
            prepared.recheck(&changed, None, None, None),
            Err(TaskPreflightError::ChangedBeforeLaunch)
        ));
        assert!(matches!(
            fixture.run(&with_path, TaskRole::Apply, None, None),
            TaskRunOutcome::Success { .. }
        ));
    }

    #[test]
    fn shell_and_script_keep_exact_argument_order_and_pinned_files() {
        let fixture = Fixture::new();
        let shell = TaskExecution {
            run: TaskRun::Shell(TaskShell {
                executable: "/bin/sh".into(),
                arguments: vec!["-c".into()],
                command: "printf '%s' shell".into(),
            }),
            working_directory: fixture.0.to_string_lossy().into_owned(),
            inherit_env: Vec::new(),
            stdin: TaskStdin::Closed,
            timeout_seconds: None,
        };
        assert!(matches!(
            fixture.run(&shell, TaskRole::Apply, None, None),
            TaskRunOutcome::Success { output, .. } if output.stdout.bytes == b"shell"
        ));
        let role_root = fixture.0.join("files/apply");
        fs::create_dir_all(&role_root).unwrap();
        let source = b"#!/bin/sh\nprintf '%s|%s|%s' \"$1\" \"$2\" \"$0\"";
        fs::write(role_root.join("main.sh"), source).unwrap();
        fs::write(role_root.join("helper"), b"helper").unwrap();
        let script = TaskExecution {
            run: TaskRun::Script(TaskScript {
                source: PinnedTaskFile {
                    path: "main.sh".into(),
                    hash: format!("sha256:{:x}", Sha256::digest(source)),
                },
                helpers: vec![PinnedTaskFile {
                    path: "helper".into(),
                    hash: format!("sha256:{:x}", Sha256::digest(b"helper")),
                }],
                interpreter: TaskInterpreter {
                    executable: "/bin/sh".into(),
                    arguments: vec!["-e".into()],
                },
                arguments: vec![literal("a b"), literal("c")],
            }),
            ..shell
        };
        let prepared = preflight(&script, TaskRole::Apply, Some(&role_root), None, None).unwrap();
        let result = prepared
            .recheck(&script, Some(&role_root), None, None)
            .unwrap()
            .launch();
        assert!(matches!(
            result,
            TaskRunOutcome::Success { output, .. }
                if output.stdout.bytes == format!("a b|c|{}", role_root.join("main.sh").display()).as_bytes()
        ));
        let prepared = preflight(&script, TaskRole::Apply, Some(&role_root), None, None).unwrap();
        fs::write(role_root.join("helper"), b"changed").unwrap();
        assert_eq!(
            prepared
                .recheck(&script, Some(&role_root), None, None)
                .err(),
            Some(TaskPreflightError::MissingScript)
        );
        assert_eq!(
            preflight(&script, TaskRole::Apply, Some(&role_root), None, None).unwrap_err(),
            TaskPreflightError::MissingScript
        );
    }

    #[test]
    fn remove_substitutes_only_whole_string_arguments() {
        let fixture = Fixture::new();
        let execution = fixture.process(
            "/bin/sh",
            vec![
                literal("-c"),
                literal("printf '%s' \"$1\""),
                literal("sh"),
                TaskArgument::ManagedData {
                    managed_data: "token".into(),
                },
            ],
        );
        let values = BTreeMap::from([("token".into(), Value::String("a b".into()))]);
        assert_eq!(
            preflight(&execution, TaskRole::Apply, None, Some(&values), None).unwrap_err(),
            TaskPreflightError::InvalidArgument
        );
        assert!(matches!(
            fixture.run(&execution, TaskRole::Remove, Some(&values), None),
            TaskRunOutcome::Success { output, .. } if output.stdout.bytes == b"a b"
        ));
        assert_eq!(
            preflight(&execution, TaskRole::Remove, None, None, None).unwrap_err(),
            TaskPreflightError::MissingManagedData("token".into())
        );
        let invalid = BTreeMap::from([("token".into(), Value::Bool(true))]);
        assert_eq!(
            preflight(&execution, TaskRole::Remove, None, Some(&invalid), None).unwrap_err(),
            TaskPreflightError::InvalidManagedData("token".into())
        );
    }

    #[test]
    fn capture_requires_complete_bounded_typed_json_object() {
        let fixture = Fixture::new();
        let capture = string_capture("/nested/value", 4);
        let good = fixture.process(
            "/bin/sh",
            vec![
                literal("-c"),
                literal("printf '%s' '{\"nested\":{\"value\":\"é\"}}'"),
            ],
        );
        assert!(matches!(
            fixture.run(&good, TaskRole::Apply, None, Some(&capture)),
            TaskRunOutcome::Success { managed_data, .. }
                if managed_data.get("token") == Some(&Value::String("é".into()))
        ));
        for (json, error) in [
            ("[]", TaskCaptureError::InvalidJsonObject),
            (
                "{\"nested\":{}}",
                TaskCaptureError::MissingField("token".into()),
            ),
            (
                "{\"nested\":{\"value\":2}}",
                TaskCaptureError::WrongType("token".into()),
            ),
            (
                "{\"nested\":{\"value\":\"12345\"}}",
                TaskCaptureError::StringTooLong("token".into()),
            ),
            ("{} {}", TaskCaptureError::InvalidJsonObject),
        ] {
            let execution = fixture.process(
                "/bin/sh",
                vec![literal("-c"), literal(&format!("printf '%s' '{json}'"))],
            );
            assert!(matches!(
                fixture.run(&execution, TaskRole::Apply, None, Some(&capture)),
                TaskRunOutcome::InvalidCapture { error: actual, .. } if actual == error
            ));
        }
        let mut invalid = capture.clone();
        invalid.get_mut("token").unwrap().secret = true;
        assert_eq!(
            preflight(&good, TaskRole::Apply, None, None, Some(&invalid)).unwrap_err(),
            TaskPreflightError::InvalidCaptureDeclaration
        );
        let mut oversized_declaration = capture.clone();
        for index in 0..16 {
            oversized_declaration.insert(format!("field-{index}"), capture["token"].clone());
        }
        assert_eq!(
            preflight(
                &good,
                TaskRole::Apply,
                None,
                None,
                Some(&oversized_declaration)
            )
            .unwrap_err(),
            TaskPreflightError::InvalidCaptureDeclaration
        );
        let mut too_short = capture.clone();
        too_short.get_mut("token").unwrap().max_bytes = Some(1);
        assert!(matches!(
            fixture.run(&good, TaskRole::Apply, None, Some(&too_short)),
            TaskRunOutcome::InvalidCapture {
                error: TaskCaptureError::StringTooLong(_),
                ..
            }
        ));
    }

    #[test]
    fn nonzero_timeout_and_bounded_output_are_distinct() {
        let fixture = Fixture::new();
        let nonzero = fixture.process("/bin/sh", vec![literal("-c"), literal("exit 7")]);
        assert!(matches!(
            fixture.run(&nonzero, TaskRole::Apply, None, None),
            TaskRunOutcome::Nonzero {
                exit_code: Some(7),
                ..
            }
        ));
        let mut timeout =
            fixture.process("/bin/sh", vec![literal("-c"), literal("exec /bin/sleep 3")]);
        timeout.timeout_seconds = Some(1);
        assert!(matches!(
            fixture.run(&timeout, TaskRole::Apply, None, None),
            TaskRunOutcome::Timeout { .. }
        ));
        let large = fixture.process(
            "/bin/sh",
            vec![
                literal("-c"),
                literal("yes x | head -c 70000; yes y | head -c 70000 >&2"),
            ],
        );
        assert!(matches!(
            fixture.run(&large, TaskRole::Apply, None, None),
            TaskRunOutcome::Success { output, .. }
                if output.stdout.bytes.len() == OUTPUT_LIMIT
                    && output.stderr.bytes.len() == OUTPUT_LIMIT
                    && output.stdout.truncated && output.stderr.truncated
        ));
        let capture = string_capture("/token", 16);
        assert!(matches!(
            fixture.run(&large, TaskRole::Apply, None, Some(&capture)),
            TaskRunOutcome::InvalidCapture {
                error: TaskCaptureError::Oversized,
                ..
            }
        ));
    }
}
