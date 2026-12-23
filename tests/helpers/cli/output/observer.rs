/// Receives each line of the observed pike output stream.
pub trait PikeOutputObserver {
    fn observe_line(&mut self, line: &str);
}

impl<F> PikeOutputObserver for F
where
    F: FnMut(&str),
{
    fn observe_line(&mut self, line: &str) {
        self(line);
    }
}

/// Deliver complete lines and keep the trailing bytes for the next read.
pub(super) fn observe_chunk(
    observer: &mut dyn PikeOutputObserver,
    pending: &mut Vec<u8>,
    bytes: &[u8],
) {
    // A read can end in the middle of a line or a UTF-8 character.
    let Some(end) = bytes.iter().rposition(|&byte| byte == b'\n') else {
        pending.extend_from_slice(bytes);
        return;
    };

    let (lines, tail) = bytes.split_at(end + 1);
    pending.extend_from_slice(lines);
    flush_lines(observer, pending);
    pending.extend_from_slice(tail);
}

/// Pass the buffered text to the observer and reuse the buffer.
pub(super) fn flush_lines(observer: &mut dyn PikeOutputObserver, pending: &mut Vec<u8>) {
    let text = std::str::from_utf8(pending).expect("invalid UTF-8 in pike output");

    for line in text.lines() {
        observer.observe_line(line);
    }

    pending.clear();
}
