//! Bounded subprocess waits for CLI fixtures.

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Output, Stdio},
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::{Duration, Instant},
};

const CLI_DEADLINE: Duration = Duration::from_secs(20);

pub(super) fn run(command: Command, root: &Path) -> Output {
    run_with_deadline(command, root, CLI_DEADLINE)
}

pub(super) fn run_with_deadline(mut command: Command, root: &Path, timeout: Duration) -> Output {
    let capture = Capture::new(root);
    command
        .stdin(Stdio::null())
        .stdout(capture.open("stdout"))
        .stderr(capture.open("stderr"));
    let mut process = Running::start(command, timeout);
    let status = loop {
        if let Some(status) = process.poll() {
            break status;
        }
    };
    Output {
        status,
        stdout: capture.read("stdout"),
        stderr: capture.read("stderr"),
    }
}

#[cfg(unix)]
pub(super) struct Terminal {
    process: Running,
    master: fs::File,
    transcript: Vec<u8>,
    capture: Capture,
    stderr_terminal: bool,
}

#[cfg(unix)]
impl Terminal {
    pub(super) fn start(
        mut command: Command,
        root: &Path,
        stdin_terminal: bool,
        stderr_terminal: bool,
    ) -> Self {
        use std::os::fd::{AsRawFd, FromRawFd};

        let (mut master, mut slave) = (-1, -1);
        // SAFETY: openpty initializes two descriptors with default terminal settings.
        assert_eq!(
            unsafe {
                libc::openpty(
                    &mut master,
                    &mut slave,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            },
            0
        );
        // SAFETY: the successful call returned two independently owned descriptors.
        let (master, slave) =
            unsafe { (fs::File::from_raw_fd(master), fs::File::from_raw_fd(slave)) };
        // SAFETY: all fcntl calls act on live descriptors owned by this function.
        unsafe {
            for fd in [master.as_raw_fd(), slave.as_raw_fd()] {
                assert_eq!(libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC), 0);
            }
            assert_eq!(
                libc::fcntl(master.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK),
                0
            );
        }
        let capture = Capture::new(root);
        command
            .stdin(if stdin_terminal {
                Stdio::from(slave.try_clone().unwrap())
            } else {
                Stdio::null()
            })
            .stderr(if stderr_terminal {
                Stdio::from(slave)
            } else {
                Stdio::from(capture.open("stderr"))
            })
            .stdout(capture.open("stdout"));
        Self {
            process: Running::start(command, CLI_DEADLINE),
            master,
            transcript: Vec::new(),
            capture,
            stderr_terminal,
        }
    }

    pub(super) fn answer(&mut self, input: &[u8]) {
        use std::io::Write;
        self.master.write_all(input).unwrap();
    }

    pub(super) fn wait_for_prompt(&mut self, prompt: &str) {
        loop {
            self.read_available();
            if String::from_utf8_lossy(&self.transcript).contains(prompt) {
                return;
            }
            assert!(
                self.process.poll().is_none(),
                "CLI exited before {prompt:?}: {}",
                String::from_utf8_lossy(&self.transcript)
            );
        }
    }

    pub(super) fn finish(mut self) -> (Output, String) {
        let status = loop {
            self.read_available();
            if let Some(status) = self.process.poll() {
                break status;
            }
        };
        // A closed PTY may report EIO or no data instead of EOF.
        let drain_deadline = Instant::now() + Duration::from_secs(1);
        while self.read_available() {
            assert!(
                Instant::now() < drain_deadline,
                "CLI terminal kept producing output after exit"
            );
        }
        let stderr = if self.stderr_terminal {
            Vec::new()
        } else {
            self.capture.read("stderr")
        };
        (
            Output {
                status,
                stdout: self.capture.read("stdout"),
                stderr,
            },
            String::from_utf8(self.transcript).unwrap(),
        )
    }

    fn read_available(&mut self) -> bool {
        use std::io::{ErrorKind, Read};

        let mut chunk = [0; 8192];
        match self.master.read(&mut chunk) {
            Ok(count) => {
                self.transcript.extend_from_slice(&chunk[..count]);
                count != 0
            }
            Err(error) if error.kind() == ErrorKind::Interrupted => true,
            Err(error)
                if error.kind() == ErrorKind::WouldBlock
                    || error.raw_os_error() == Some(libc::EIO) =>
            {
                false
            }
            Err(error) => panic!("reading CLI terminal: {error}"),
        }
    }
}

pub(super) struct Running {
    child: Child,
    description: String,
    timeout: Duration,
    deadline: Instant,
}

impl Running {
    pub(super) fn start(mut command: Command, timeout: Duration) -> Self {
        let description = format!("{command:?}");
        let deadline = Instant::now() + timeout;
        let child = command
            .spawn()
            .unwrap_or_else(|error| panic!("{description}: {error}"));
        Self {
            child,
            description,
            timeout,
            deadline,
        }
    }

    pub(super) fn poll(&mut self) -> Option<ExitStatus> {
        let status = self.child.try_wait().unwrap();
        if status.is_none() {
            assert!(
                Instant::now() < self.deadline,
                "{} exceeded the test deadline of {:?}",
                self.description,
                self.timeout
            );
            thread::sleep(Duration::from_millis(5));
        }
        status
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            stop(&mut self.child);
        }
    }
}

fn stop(child: &mut Child) {
    let _ = child.kill();
    let deadline = Instant::now() + Duration::from_secs(2);
    while matches!(child.try_wait(), Ok(None)) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
}

struct Capture(PathBuf);

impl Capture {
    fn new(root: &Path) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = root.join(format!(
            ".child-output-{}",
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn open(&self, name: &str) -> fs::File {
        fs::File::create(self.0.join(name)).unwrap()
    }

    fn read(&self, name: &str) -> Vec<u8> {
        fs::read(self.0.join(name)).unwrap()
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
