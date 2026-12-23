use super::observer::{flush_lines, observe_chunk, PikeOutputObserver};

use std::process::Stdio;

pub(crate) enum PikeOutputStream<'a> {
    Inherit,
    Capture(Vec<u8>),
    Observe {
        observer: Box<dyn PikeOutputObserver + 'a>,
        pending: Vec<u8>,
    },
}

impl<'a> PikeOutputStream<'a> {
    pub fn capture() -> Self {
        Self::Capture(Vec::new())
    }

    pub fn observe<O>(observer: O) -> Self
    where
        O: PikeOutputObserver + 'a,
    {
        Self::Observe {
            observer: Box::new(observer),
            pending: Vec::new(),
        }
    }

    pub fn push(&mut self, bytes: &[u8]) {
        match self {
            Self::Inherit => unreachable!("inherited streams have no pipe"),
            Self::Capture(output) => output.extend_from_slice(bytes),
            Self::Observe { observer, pending } => observe_chunk(observer.as_mut(), pending, bytes),
        }
    }

    /// Deliver a final line without a trailing newline.
    pub fn flush(&mut self) {
        if let Self::Observe { observer, pending } = self {
            flush_lines(observer.as_mut(), pending);
        }
    }

    pub fn finish(&mut self) -> Option<String> {
        self.flush();

        let Self::Capture(output) = self else {
            return None;
        };

        let bytes = std::mem::take(output);
        Some(String::from_utf8(bytes).expect("invalid UTF-8 in pike output"))
    }
}

impl<'a> From<&PikeOutputStream<'a>> for Stdio {
    fn from(stream: &PikeOutputStream<'a>) -> Self {
        match stream {
            PikeOutputStream::Inherit => Stdio::inherit(),
            PikeOutputStream::Capture(_) | PikeOutputStream::Observe { .. } => Stdio::piped(),
        }
    }
}
