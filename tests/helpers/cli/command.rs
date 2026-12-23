use super::output::PikeOutputStream;
use super::{PikeOutput, PikeOutputObserver, PikeProcess};
use crate::helpers::TESTS_DIR;

use std::ffi::OsStr;
use std::io::{self, Write};
use std::path::Path;
use std::process::{Command, Stdio};

#[must_use]
pub struct PikeCommand<'a> {
    command: Command,
    input: Option<Vec<u8>>,
    stdout: PikeOutputStream<'a>,
    stderr: PikeOutputStream<'a>,
}

pub fn pike<'a, I, S>(args: I) -> PikeCommand<'a>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut command = Command::new(env!("CARGO_BIN_EXE_cargo-pike"));
    command.arg("pike").args(args).current_dir(TESTS_DIR);

    PikeCommand {
        command,
        input: None,
        stdout: PikeOutputStream::Inherit,
        stderr: PikeOutputStream::Inherit,
    }
}

impl<'a> PikeCommand<'a> {
    pub fn current_dir<P>(mut self, dir: P) -> Self
    where
        P: AsRef<Path>,
    {
        self.command.current_dir(dir);
        self
    }

    pub fn env<K, V>(mut self, key: K, value: V) -> Self
    where
        K: AsRef<OsStr>,
        V: AsRef<OsStr>,
    {
        self.command.env(key, value);
        self
    }

    pub fn input<B>(mut self, input: B) -> Self
    where
        B: Into<Vec<u8>>,
    {
        self.command.stdin(Stdio::piped());
        self.input = Some(input.into());

        self
    }

    pub fn capture_stdout(mut self) -> Self {
        self.stdout = PikeOutputStream::capture();
        self
    }

    pub fn capture_stderr(mut self) -> Self {
        self.stderr = PikeOutputStream::capture();
        self
    }

    /// Observe stdout line by line instead of keeping it in the output.
    pub fn on_stdout<O>(mut self, observer: O) -> Self
    where
        O: PikeOutputObserver + 'a,
    {
        self.stdout = PikeOutputStream::observe(observer);
        self
    }

    /// Observe stderr line by line instead of keeping it in the output.
    pub fn on_stderr<O>(mut self, observer: O) -> Self
    where
        O: PikeOutputObserver + 'a,
    {
        self.stderr = PikeOutputStream::observe(observer);
        self
    }

    /// Spawns child and wraps it in [`PikeProcess`] object.
    pub fn spawn(self) -> io::Result<PikeProcess<'a>> {
        let Self {
            mut command,
            input,
            stdout,
            stderr,
        } = self;

        let mut child = command.stdout(&stdout).stderr(&stderr).spawn()?;

        // Write input to stdin.
        if let Some(input) = input {
            let mut stdin = child.stdin.take().unwrap();
            stdin.write_all(&input)?;
        }

        Ok(PikeProcess::new(child, stdout, stderr))
    }

    #[must_use]
    pub fn run(self) -> PikeOutput {
        self.spawn().expect("failed to execute pike").wait()
    }

    #[track_caller]
    pub fn run_ok(self) -> PikeOutput {
        let output = self.run();

        assert!(
            output.status.success(),
            "pike failed: {}\n{}",
            output.status,
            output.stderr.as_deref().unwrap_or_default()
        );

        output
    }
}
