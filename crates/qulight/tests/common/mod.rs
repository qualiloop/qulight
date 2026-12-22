//! Shared helpers for tests that start the `qulight` binary.
//!
//! Every child process a test starts must be owned by a [`ChildGuard`]. The guard kills and
//! waits for the child when it is dropped, which also happens when the test panics or a wait
//! times out, so no `qulight` process outlives the test run.

#![allow(
    dead_code,
    unreachable_pub,
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    reason = "test code fails loudly; each test file uses a different part"
)]

use std::io::Read;
use std::ops::{Deref, DerefMut};
use std::process::{Child, Command, ExitStatus, Output};
use std::time::{Duration, Instant};

/// Longest a test waits for a child before it kills it and fails.
pub const CHILD_TIMEOUT: Duration = Duration::from_secs(60);

/// Owns a child process; kills and waits for it on drop.
pub struct ChildGuard(Child);

impl ChildGuard {
    pub fn spawn(cmd: &mut Command) -> Self {
        Self(cmd.spawn().expect("start the qulight binary"))
    }

    /// Waits up to `timeout` for the child to exit on its own. On timeout the child is
    /// killed (by the drop of the guard, during the panic) and the test fails.
    pub fn wait_within(&mut self, timeout: Duration) -> ExitStatus {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self.0.try_wait().expect("poll the child") {
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "child {} still running after {timeout:?}",
                self.0.id()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Like `Child::wait_with_output`, but bounded by `timeout`. Standard output and error
    /// are read on their own threads so a full pipe cannot stall the child.
    pub fn output_within(mut self, timeout: Duration) -> Output {
        let readers = [
            self.0.stdout.take().map(drain),
            self.0.stderr.take().map(drain),
        ];
        let status = self.wait_within(timeout);
        let [stdout, stderr] = readers.map(|r| r.map_or_default(|h| h.join().unwrap()));
        Output {
            status,
            stdout,
            stderr,
        }
    }

    /// Kills the child, waits for it and returns what it wrote to standard error.
    pub fn kill_and_stderr(&mut self) -> String {
        let stderr = self.0.stderr.take();
        let _ = self.0.kill();
        let _ = self.0.wait();
        let mut text = String::new();
        if let Some(mut s) = stderr {
            let mut bytes = Vec::new();
            let _ = s.read_to_end(&mut bytes);
            text = String::from_utf8_lossy(&bytes).into_owned();
        }
        text
    }
}

fn drain<R: Read + Send + 'static>(mut r: R) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = r.read_to_end(&mut buf);
        buf
    })
}

impl Deref for ChildGuard {
    type Target = Child;
    fn deref(&self) -> &Child {
        &self.0
    }
}

impl DerefMut for ChildGuard {
    fn deref_mut(&mut self) -> &mut Child {
        &mut self.0
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// `Command::output` replacement: the child runs under a guard with a time limit.
pub trait RunGuarded {
    fn run_guarded(&mut self) -> Output;
}

impl RunGuarded for Command {
    fn run_guarded(&mut self) -> Output {
        use std::process::Stdio;
        let child = ChildGuard::spawn(
            self.stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped()),
        );
        child.output_within(CHILD_TIMEOUT)
    }
}
