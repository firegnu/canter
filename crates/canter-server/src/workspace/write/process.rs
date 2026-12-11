use super::{Error, Result};
use canter_protocol::WorkspaceGitReason;
use nix::{
    sys::signal::{Signal, killpg},
    unistd::{Pid, setsid},
};
use std::{
    collections::VecDeque,
    io,
    process::{ExitStatus, Stdio},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::Command,
};

const OUTPUT_LIMIT: usize = 32 * 1024;
const DATA_LIMIT: usize = 8 * 1024 * 1024;

pub(in crate::http) struct Output {
    pub status: ExitStatus,
    stdout: Tail,
    stderr: Tail,
}

struct Tail {
    bytes: Vec<u8>,
    clipped: bool,
}

async fn tail(mut pipe: impl AsyncRead + Unpin, limit: usize) -> io::Result<Tail> {
    let mut bytes = VecDeque::new();
    let mut clipped = false;
    let mut buf = [0; 8192];
    loop {
        let n = pipe.read(&mut buf).await?;
        if n == 0 {
            return Ok(Tail {
                bytes: bytes.into(),
                clipped,
            });
        }
        let excess = (bytes.len() + n).saturating_sub(limit);
        clipped |= excess != 0;
        bytes.drain(..excess);
        bytes.extend(&buf[..n]);
    }
}

impl Output {
    pub fn has_stdout(&self) -> bool {
        !self.stdout.bytes.is_empty()
    }

    pub fn text(&self) -> Result<&str> {
        if self.stdout.clipped {
            return Err(Error::invalid("git data exceeded the limit"));
        }
        std::str::from_utf8(&self.stdout.bytes)
            .map_err(|_| Error::invalid("git returned non-UTF-8 data"))
    }

    pub fn output(&self) -> String {
        let start = self
            .stdout
            .bytes
            .len()
            .saturating_sub(OUTPUT_LIMIT - self.stderr.bytes.len());
        let mut bytes = self.stdout.bytes[start..].to_vec();
        bytes.extend_from_slice(&self.stderr.bytes);
        String::from_utf8_lossy(&bytes).into_owned()
    }

    pub fn failure(&self, reason: Option<WorkspaceGitReason>) -> Error {
        let output = self.output();
        let reason = reason.or_else(|| {
            // Git prints the lock pathname on both index and ref lock collisions.
            (output
                .split('\'')
                .any(|s| s.ends_with(".lock") && std::path::Path::new(s).exists())
                || (output.contains(".lock")
                    && (output.contains("File exists") || output.contains("already exists"))))
            .then_some(WorkspaceGitReason::Locked)
        });
        Error::git("git command failed", reason, Some(output))
    }

    pub fn check(self) -> Result<Self> {
        if self.status.success() {
            Ok(self)
        } else {
            Err(self.failure(None))
        }
    }
}

struct ProcessGroup(Option<Pid>);

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        if let Some(pid) = self.0 {
            let _ = killpg(pid, Signal::SIGKILL);
        }
    }
}

// The handler owns the group guard. Dropping the HTTP request or its deadline
// cancels children even while a hook or transport still holds a pipe open.
pub(in crate::http) async fn capture(cmd: &mut Command) -> Result<Output> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    unsafe {
        cmd.pre_exec(|| setsid().map(|_| ()).map_err(io::Error::from));
    }
    let mut child = cmd.spawn()?;
    let mut group = ProcessGroup(Some(Pid::from_raw(child.id().unwrap() as i32)));
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let (status, stdout, stderr) = tokio::try_join!(
        child.wait(),
        tail(stdout, DATA_LIMIT),
        tail(stderr, OUTPUT_LIMIT)
    )?;
    group.0 = None;
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}
