mod observer;
mod stream;

pub use observer::PikeOutputObserver;
pub(super) use stream::PikeOutputStream;

use std::process::ExitStatus;

#[derive(Debug)]
pub struct PikeOutput {
    pub status: ExitStatus,
    /// `None` unless stdout was captured.
    pub stdout: Option<String>,
    /// `None` unless stderr was captured.
    pub stderr: Option<String>,
}
