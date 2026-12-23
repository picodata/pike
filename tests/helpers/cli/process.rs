use super::output::PikeOutputStream;
use super::PikeOutput;

use nix::errno::Errno;
use nix::poll::{poll, PollFd, PollFlags};
use nix::unistd::read;
use std::os::fd::AsFd;
use std::process::{Child, ExitStatus};
use std::{fmt, io};

const POLL_INTERVAL_MS: u16 = 50;

#[must_use = "dropping the handle stops the process"]
pub struct PikeProcess<'a> {
    child: Child,
    stdout_stream: PikeOutputStream<'a>,
    stderr_stream: PikeOutputStream<'a>,
}

impl<'a> PikeProcess<'a> {
    /// Take ownership of the child and its output handlers.
    pub(super) fn new(
        child: Child,
        stdout_stream: PikeOutputStream<'a>,
        stderr_stream: PikeOutputStream<'a>,
    ) -> Self {
        Self {
            child,
            stdout_stream,
            stderr_stream,
        }
    }

    /// Process output while pike runs, then return its exit status and captured text.
    pub fn wait(mut self) -> PikeOutput {
        let status = self.wait_for_exit().expect("failed to wait for pike");

        PikeOutput {
            status,
            stdout: self.stdout_stream.finish(),
            stderr: self.stderr_stream.finish(),
        }
    }

    /// Check for exit periodically because the supervisor can keep the pipes open.
    /// Once pike exits, drain queued data without waiting for the supervisor to exit.
    fn wait_for_exit(&mut self) -> io::Result<ExitStatus> {
        let stdout = self.child.stdout.take();
        let stderr = self.child.stderr.take();

        let mut pipes = OutputPipes::default();
        pipes.register(stdout.as_ref(), &mut self.stdout_stream);
        pipes.register(stderr.as_ref(), &mut self.stderr_stream);

        while !pipes.is_empty() {
            let status = self.child.try_wait()?;
            let timeout_ms = status.map_or(POLL_INTERVAL_MS, |_| 0);

            if pipes.poll(timeout_ms)? {
                pipes.read_ready()?;
            } else if let Some(status) = status {
                return Ok(status);
            }
        }

        self.child.wait()
    }
}

impl fmt::Debug for PikeProcess<'_> {
    /// Show the child without requiring log observers to implement `Debug`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PikeProcess")
            .field("child", &self.child)
            .finish_non_exhaustive()
    }
}

impl Drop for PikeProcess<'_> {
    /// Kill and reap a running child if the test returns early or panics.
    fn drop(&mut self) {
        if let Ok(None) = self.child.try_wait() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// Each descriptor and its output handler share the same index.
#[derive(Default)]
struct OutputPipes<'fd, 'a> {
    fds: Vec<PollFd<'fd>>,
    streams: Vec<&'fd mut PikeOutputStream<'a>>,
}

impl<'fd, 'a> OutputPipes<'fd, 'a> {
    /// Register a captured or observed stream. Inherited streams have no pipe.
    fn register<P>(&mut self, pipe: Option<&'fd P>, stream: &'fd mut PikeOutputStream<'a>)
    where
        P: AsFd,
    {
        if let Some(pipe) = pipe {
            self.fds.push(Self::create_fd(pipe));
            self.streams.push(stream);
        }
    }

    /// Remove both entries at EOF and deliver any unterminated line.
    fn unregister(&mut self, index: usize) {
        self.fds.swap_remove(index);
        self.streams.swap_remove(index).flush();
    }

    /// Once no pipes remain, the caller can block in `Child::wait`.
    fn is_empty(&self) -> bool {
        self.fds.is_empty()
    }

    /// Return `true` for data or a pipe closure and `false` on timeout.
    /// A zero timeout checks readiness immediately.
    fn poll(&mut self, timeout_ms: u16) -> io::Result<bool> {
        loop {
            match poll(&mut self.fds, timeout_ms) {
                Ok(ready) => return Ok(ready > 0),
                Err(Errno::EINTR) => {}
                Err(err) => return Err(err.into()),
            }
        }
    }

    /// Read one chunk per ready pipe so a busy stream cannot starve the other.
    fn read_ready(&mut self) -> io::Result<()> {
        let mut buffer = [0; 8192];

        // Walk backwards so swap_remove only moves entries already visited.
        for i in (0..self.fds.len()).rev() {
            if !self.fds[i].any().unwrap() {
                continue;
            }

            // POLLHUP can still have buffered data. Only a zero read is EOF.
            match read(&self.fds[i], &mut buffer) {
                Ok(0) => self.unregister(i),
                Ok(n) => self.streams[i].push(&buffer[..n]),
                Err(Errno::EINTR) => {}
                Err(err) => return Err(err.into()),
            }
        }

        Ok(())
    }

    fn create_fd<P>(fd: &P) -> PollFd<'_>
    where
        P: AsFd,
    {
        PollFd::new(fd.as_fd(), PollFlags::POLLIN)
    }
}
