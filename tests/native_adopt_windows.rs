//! Exercise Windows adoption through a private native console and disposable NTFS paths.

#![cfg(windows)]

use std::{
    fs::{self, File, OpenOptions},
    io::{self, IsTerminal, Write},
    os::windows::{io::AsRawHandle, process::CommandExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

use serde_json::{Value, json};
use windows_sys::Win32::System::{
    Console::{
        CONSOLE_SCREEN_BUFFER_INFO, COORD, FillConsoleOutputCharacterW, GetConsoleScreenBufferInfo,
        INPUT_RECORD, INPUT_RECORD_0, KEY_EVENT, KEY_EVENT_RECORD, KEY_EVENT_RECORD_0,
        ReadConsoleOutputCharacterW, SetConsoleCursorPosition, WriteConsoleInputW,
    },
    Threading::CREATE_NEW_CONSOLE,
};

#[allow(dead_code)]
#[path = "support/child.rs"]
mod child;
#[path = "../src/schema_generation.rs"]
mod schema_generation;

const FIXTURE_ENV: &str = "LOADOUT_ADOPTION_PRIVATE_CONSOLE_FIXTURE";
const PROBE_ENV: &str = "LOADOUT_ADOPTION_PRIVATE_CONSOLE_PROBE";
const PROMPT: &str = "Adopt these resources?";
const PROFILE: &str = "portable/profiles/base.yaml";
const STATE: &str = "state/loadout/state.json";
const COPY: &str = "home/file";
const TASK: &str = "home/effect";
const ADOPT: &[&str] = &["adopt", "base/file", "base/job"];

struct Fixture(PathBuf);

impl Fixture {
    fn create(name: &str) -> Self {
        let parent = std::env::var_os("LOADOUT_NATIVE_FIXTURE_ROOT")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let root = parent.join(format!(
            "loadout-adopt-console-{}-{name}",
            std::process::id()
        ));
        fs::create_dir(&root).unwrap();
        Self(root)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn command(root: &Path, arguments: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_loadout"));
    command
        .current_dir(root.join("cwd"))
        .env("HOME", root.join("home"))
        .env("USERPROFILE", root.join("home"))
        .env("APPDATA", root.join("config"))
        .env("LOCALAPPDATA", root.join("state"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("XDG_STATE_HOME", root.join("state"))
        .args(arguments)
        .args(["--config", "../portable/config.yaml"]);
    command
}

fn powershell() -> PathBuf {
    PathBuf::from(std::env::var_os("SystemRoot").unwrap())
        .join("System32/WindowsPowerShell/v1.0/powershell.exe")
}

fn profile(root: &Path, resources: Value) {
    // JSON is a valid profile YAML document.
    let profile = json!({
        "schema_version": schema_generation::CURRENT_MANAGED_GENERATION,
        "id": "base",
        "resources": resources,
    });
    fs::write(root.join(PROFILE), profile.to_string()).unwrap();
}

fn prepare(root: &Path) {
    for directory in [
        "captures",
        "cwd",
        "home",
        "config",
        "state",
        "portable/profiles",
        "store",
    ] {
        fs::create_dir_all(root.join(directory)).unwrap();
    }
    fs::write(
        root.join("portable/config.yaml"),
        "schema_version: 2\ndefault_profile: base\nprofile_discovery: {paths: [profiles]}\nstores: {files: {type: local, properties: {path: ../store}}}\n",
    )
    .unwrap();
    fs::write(root.join("store/file"), "matching").unwrap();
    fs::write(root.join(COPY), "matching").unwrap();
    fs::write(root.join(TASK), "existing").unwrap();
    for directory in ["store/tree", "cwd/junction-referent"] {
        fs::create_dir(root.join(directory)).unwrap();
        fs::write(root.join(directory).join("leaf"), "matching").unwrap();
    }
    fs::write(
        root.join("store/task.ps1"),
        r#"param([string] $Action)
$ErrorActionPreference = 'Stop'
$effect = [IO.Path]::Combine($PWD.Path, 'effect')
switch ($Action) {
    'observe' {
        [IO.File]::AppendAllText("$effect.observed", "observe`n")
        if ([IO.File]::Exists($effect)) { exit 0 }
        exit 1
    }
    'apply' { [IO.File]::WriteAllText($effect, 'unexpected apply') }
    'remove' {
        if (![IO.File]::Exists([IO.Path]::Combine($PWD.Path, 'file'))) { exit 5 }
        [IO.File]::Delete($effect)
    }
}
exit 0
"#,
    )
    .unwrap();
    let execution = |action| {
        json!({
            "working_directory": root.join("home"),
            "inherit_env": ["SystemRoot"],
            "timeout_seconds": 10,
            "run": {"script": {
                "source": {"store": "files", "path": "task.ps1"},
                "helpers": [],
                "interpreter": {
                    "executable": powershell(),
                    "arguments": ["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "RemoteSigned", "-File"],
                },
                "arguments": [action],
            }},
        })
    };
    profile(
        root,
        json!({
            "file": {"type": "file", "properties": {
                "kind": "file", "operation": "copy",
                "source": {"store": "files", "path": "file"}, "target": "~/file",
            }},
            "job": {"type": "task", "depends_on": ["file"], "properties": {
                "observe": execution("observe"), "apply": execution("apply"),
                "remove": execution("remove"),
            }},
            "tree": {"type": "file", "properties": {
                "kind": "directory", "operation": "copy",
                "source": {"store": "files", "path": "tree"}, "target": "~/tree",
            }},
        }),
    );
}

struct Console {
    input: File,
    output: File,
}

impl Console {
    fn open() -> Self {
        let open = |name| {
            OpenOptions::new()
                .read(true)
                .write(true)
                .open(name)
                .unwrap()
        };
        let console = Self {
            input: open("CONIN$"),
            output: open("CONOUT$"),
        };
        assert!(console.input.is_terminal());
        assert!(console.output.is_terminal());
        console
    }

    fn info(&self) -> CONSOLE_SCREEN_BUFFER_INFO {
        let mut info = CONSOLE_SCREEN_BUFFER_INFO::default();
        // SAFETY: The console screen handle and output structure remain valid for the call.
        require_console(unsafe {
            GetConsoleScreenBufferInfo(self.output.as_raw_handle() as _, &mut info)
        });
        info
    }

    fn reset(&self) {
        let size = self.info().dwSize;
        let mut filled = 0;
        let start = COORD::default();
        // SAFETY: The screen handle and output count are valid for these synchronous operations.
        unsafe {
            require_console(FillConsoleOutputCharacterW(
                self.output.as_raw_handle() as _,
                u16::from(b' '),
                u32::try_from(i32::from(size.X) * i32::from(size.Y)).unwrap(),
                start,
                &mut filled,
            ));
            require_console(SetConsoleCursorPosition(
                self.output.as_raw_handle() as _,
                start,
            ));
        }
    }

    fn transcript(&self) -> String {
        let info = self.info();
        let width = usize::try_from(info.dwSize.X).unwrap();
        let mut characters =
            vec![0; width * (usize::try_from(info.dwCursorPosition.Y).unwrap() + 1)];
        let mut count = 0;
        // SAFETY: The allocated buffer contains the advertised number of writable UTF-16 units.
        require_console(unsafe {
            ReadConsoleOutputCharacterW(
                self.output.as_raw_handle() as _,
                characters.as_mut_ptr(),
                u32::try_from(characters.len()).unwrap(),
                COORD::default(),
                &mut count,
            )
        });
        characters[..count as usize]
            .chunks(width)
            .map(|row| String::from_utf16_lossy(row).trim_end().to_owned())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn start(&self, mut command: Command, input: bool, output: bool) -> child::Running {
        command
            .stdin(if input {
                Stdio::from(self.input.try_clone().unwrap())
            } else {
                Stdio::null()
            })
            .stderr(if output {
                Stdio::from(self.output.try_clone().unwrap())
            } else {
                Stdio::null()
            })
            .stdout(Stdio::from(self.output.try_clone().unwrap()));
        child::Running::start(command, Duration::from_secs(45))
    }

    fn wait_for_prompt(&self, process: &mut child::Running, prompt: &str) {
        loop {
            let transcript = self.transcript();
            if transcript.contains(prompt) {
                return;
            }
            assert!(
                process.poll().is_none(),
                "CLI exited before {prompt:?}: {transcript}"
            );
        }
    }

    fn answer(&self, answer: &str) {
        let events = answer
            .encode_utf16()
            .map(|character| INPUT_RECORD {
                EventType: KEY_EVENT as u16,
                Event: INPUT_RECORD_0 {
                    KeyEvent: KEY_EVENT_RECORD {
                        bKeyDown: 1,
                        wRepeatCount: 1,
                        wVirtualKeyCode: if character == 13 { 13 } else { 0 },
                        uChar: KEY_EVENT_RECORD_0 {
                            UnicodeChar: character,
                        },
                        ..Default::default()
                    },
                },
            })
            .collect::<Vec<_>>();
        let mut count = 0;
        // SAFETY: The input console and event buffer remain valid for the synchronous write.
        require_console(unsafe {
            WriteConsoleInputW(
                self.input.as_raw_handle() as _,
                events.as_ptr(),
                events.len() as u32,
                &mut count,
            )
        });
        assert_eq!(count as usize, events.len());
    }

    fn finish(&self, mut process: child::Running, expected: i32) {
        loop {
            if let Some(status) = process.poll() {
                assert_eq!(status.code(), Some(expected), "{}", self.transcript());
                return;
            }
        }
    }
}

fn require_console(result: i32) {
    assert_ne!(
        result,
        0,
        "private Windows console: {}",
        io::Error::last_os_error()
    );
}

fn exercise_console(root: &Path) {
    prepare(root);
    let console = Console::open();
    let observed = root.join("home/effect.observed");

    for (input, output) in [(true, false), (false, true)] {
        console.reset();
        console.finish(console.start(command(root, ADOPT), input, output), 2);
        if output {
            assert!(
                console
                    .transcript()
                    .contains("standard input and standard error")
            );
        }
        assert!(!root.join("state/loadout").exists());
        assert!(!observed.exists());
    }

    let mut junction = Command::new(powershell());
    junction
        .args(["-NoProfile", "-NonInteractive", "-Command", "New-Item -ErrorAction Stop -ItemType Junction -Path $env:LOADOUT_JUNCTION -Target $env:LOADOUT_REFERENT | Out-Null"])
        .env("LOADOUT_JUNCTION", root.join("home/tree"))
        .env("LOADOUT_REFERENT", root.join("cwd/junction-referent"));
    let output = child::run(junction, &root.join("captures"));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    console.reset();
    console.finish(
        console.start(command(root, &["adopt", "base/tree"]), true, true),
        2,
    );
    assert!(!root.join(STATE).exists());
    assert_eq!(
        fs::read_to_string(root.join("cwd/junction-referent/leaf")).unwrap(),
        "matching"
    );
    fs::remove_dir(root.join("home/tree")).unwrap();

    console.reset();
    let mut declined = console.start(command(root, ADOPT), true, true);
    console.wait_for_prompt(&mut declined, "Allow observations?");
    assert!(!observed.exists());
    console.answer("o\r");
    console.wait_for_prompt(&mut declined, PROMPT);
    assert_eq!(fs::read_to_string(&observed).unwrap(), "observe\n");
    let contender = console.start(command(root, ADOPT), true, true);
    console.finish(contender, 2);
    assert!(console.transcript().contains("state lock is already held"));
    assert_eq!(fs::read_to_string(&observed).unwrap(), "observe\n");
    console.answer("n\r");
    console.finish(declined, 2);
    assert!(!root.join(STATE).exists());

    console.reset();
    let mut changed = console.start(command(root, ADOPT), true, true);
    console.wait_for_prompt(&mut changed, "Allow observations?");
    console.answer("o\r");
    console.wait_for_prompt(&mut changed, PROMPT);
    fs::write(root.join(COPY), "changed at confirmation").unwrap();
    console.answer("y\r");
    console.finish(changed, 2);
    assert!(!root.join(STATE).exists());
    assert_eq!(
        fs::read_to_string(root.join(COPY)).unwrap(),
        "changed at confirmation"
    );
    fs::write(root.join(COPY), "matching").unwrap();

    fs::create_dir(root.join("home/tree")).unwrap();
    fs::write(root.join("home/tree/leaf"), "matching").unwrap();
    console.reset();
    let mut adoption = console.start(
        command(
            root,
            &[
                "adopt",
                "--allow-observe",
                "base/file",
                "base/job",
                "base/tree",
            ],
        ),
        true,
        true,
    );
    console.wait_for_prompt(&mut adoption, PROMPT);
    console.answer("y\r");
    console.finish(adoption, 0);
    assert_eq!(fs::read_to_string(root.join(COPY)).unwrap(), "matching");
    assert_eq!(fs::read_to_string(root.join(TASK)).unwrap(), "existing");
    assert_eq!(
        fs::read_to_string(root.join("home/tree/leaf")).unwrap(),
        "matching"
    );
    let state: Value = serde_json::from_slice(&fs::read(root.join(STATE)).unwrap()).unwrap();
    assert!(state["active_operation"].is_null());
    assert_eq!(state["resources"].as_object().unwrap().len(), 3);
    assert_eq!(
        state["resources"]["base/job"]["effect"]["origin"],
        "adoption"
    );

    profile(root, json!({}));
    let output = child::run(
        command(root, &["apply", "--yes", "--allow-observe"]),
        &root.join("captures"),
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!root.join(COPY).exists());
    assert!(!root.join(TASK).exists());
    assert!(!root.join("home/tree").exists());
    assert_eq!(
        fs::read_to_string(root.join("store/file")).unwrap(),
        "matching"
    );
}

#[test]
fn native_console_fixture_synchronizes() {
    const TEST: &str = "native_console_fixture_synchronizes";
    if std::env::var_os(PROBE_ENV).is_some() {
        assert!(io::stdin().is_terminal());
        assert!(io::stderr().is_terminal());
        eprint!("fixture input?");
        io::stderr().flush().unwrap();
        let mut line = String::new();
        io::stdin().read_line(&mut line).unwrap();
        assert_eq!(line.trim_end(), "y");
        return;
    }
    if std::env::var_os(FIXTURE_ENV).is_some() {
        let console = Console::open();
        let mut probe = test_command(TEST);
        probe.env(PROBE_ENV, "");
        let mut process = console.start(probe, true, true);
        console.wait_for_prompt(&mut process, "fixture input?");
        console.answer("y\r");
        console.finish(process, 0);
        return;
    }
    with_console(TEST, "io");
}

#[test]
fn adoption_uses_native_console_and_publishes_a_complete_batch() {
    if let Some(root) = std::env::var_os(FIXTURE_ENV) {
        exercise_console(Path::new(&root));
    } else {
        with_console(
            "adoption_uses_native_console_and_publishes_a_complete_batch",
            "adopt",
        );
    }
}

#[test]
fn update_uses_native_console_and_preserves_known() {
    const TEST: &str = "update_uses_native_console_and_preserves_known";
    const UPDATE_PROMPT: &str = "Apply this update?";
    let Some(root) = std::env::var_os(FIXTURE_ENV) else {
        with_console(TEST, "update");
        return;
    };
    let root = Path::new(&root);
    prepare(root);
    let declaration: Value =
        serde_json::from_slice(&fs::read(root.join(PROFILE)).unwrap()).unwrap();
    let mut job = declaration["resources"]["job"].clone();
    job.as_object_mut().unwrap().remove("depends_on");
    fs::remove_file(root.join(TASK)).unwrap();
    profile(root, json!({"job": job}));
    let applied = child::run(
        command(root, &["apply", "--yes", "--allow-observe"]),
        &root.join("captures"),
    );
    assert!(
        applied.status.success(),
        "{}",
        String::from_utf8_lossy(&applied.stderr)
    );

    let before = fs::read(root.join(STATE)).unwrap();
    let mut update = job["properties"]["apply"].clone();
    update["run"]["script"]["source"]["path"] = json!("update tools.ps1");
    update["run"]["script"]["arguments"] = json!(["next value"]);
    job["properties"]["update"] = update;
    fs::write(
        root.join("store/update tools.ps1"),
        "param([string] $Content)
[IO.File]::WriteAllText([IO.Path]::Combine($PWD.Path, 'effect'), $Content)
",
    )
    .unwrap();
    profile(root, json!({"job": job}));

    let console = Console::open();
    let arguments = ["update", "--allow-observe"];
    console.reset();
    let mut declined = console.start(command(root, &arguments), true, true);
    console.wait_for_prompt(&mut declined, UPDATE_PROMPT);
    console.answer("n\r");
    console.finish(declined, 2);
    assert_eq!(fs::read(root.join(STATE)).unwrap(), before);
    assert_eq!(
        fs::read_to_string(root.join(TASK)).unwrap(),
        "unexpected apply"
    );

    console.reset();
    let mut confirmed = console.start(command(root, &arguments), true, true);
    console.wait_for_prompt(&mut confirmed, UPDATE_PROMPT);
    console.answer("y\r");
    console.finish(confirmed, 0);
    assert_eq!(fs::read_to_string(root.join(TASK)).unwrap(), "next value");
    assert_eq!(fs::read(root.join(STATE)).unwrap(), before);
}

fn test_command(name: &str) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command.args(["--exact", name, "--nocapture"]);
    command
}

fn with_console(name: &str, fixture_name: &str) {
    let fixture = Fixture::create(fixture_name);
    let mut helper = test_command(name);
    helper
        .creation_flags(CREATE_NEW_CONSOLE)
        .env(FIXTURE_ENV, &fixture.0);
    let output = child::run_with_deadline(helper, &fixture.0, Duration::from_secs(150));
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}
