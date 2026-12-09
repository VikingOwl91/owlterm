//! XTVERSION (`CSI > q`, `CSI > 0 q`): vte does not hand this query to the
//! terminal, so the PTY reader spots it in the raw byte stream and answers
//! it itself.

pub const REPLY: &str = concat!("\x1bP>|owlterm ", env!("CARGO_PKG_VERSION"), "\x1b\\");

/// Byte-at-a-time matcher, so a query split across two reads still counts.
#[derive(Default)]
pub struct Scanner {
    state: State,
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum State {
    #[default]
    Idle,
    Esc,
    Csi,
    Gt,
    Zero,
}

impl Scanner {
    /// Scans `bytes` and returns the length up to and including the first
    /// completed query, if any. Outside a sequence it skips to the next ESC
    /// instead of looking at every byte.
    pub fn find(&mut self, bytes: &[u8]) -> Option<usize> {
        let mut i = 0;
        while i < bytes.len() {
            if self.state == State::Idle {
                i += memchr::memchr(0x1b, &bytes[i..])?;
            }
            i += 1;
            if self.feed(bytes[i - 1]) {
                return Some(i);
            }
        }
        None
    }

    /// Feeds one byte; true when it completes a query.
    fn feed(&mut self, byte: u8) -> bool {
        self.state = match (self.state, byte) {
            (State::Gt | State::Zero, b'q') => {
                self.state = State::Idle;
                return true;
            }
            (_, 0x1b) => State::Esc,
            (State::Esc, b'[') => State::Csi,
            (State::Csi, b'>') => State::Gt,
            (State::Gt, b'0') => State::Zero,
            _ => State::Idle,
        };
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn matches(chunks: &[&[u8]]) -> usize {
        let mut s = Scanner::default();
        let mut found = 0;
        for chunk in chunks {
            let mut rest = *chunk;
            while let Some(len) = s.find(rest) {
                found += 1;
                rest = &rest[len..];
            }
        }
        found
    }

    #[test]
    fn finds_both_forms() {
        assert_eq!(matches(&[b"\x1b[>q"]), 1);
        assert_eq!(matches(&[b"ab\x1b[>0qcd\x1b[>q"]), 2);
    }

    #[test]
    fn split_across_reads() {
        assert_eq!(matches(&[b"\x1b[", b">0", b"q"]), 1);
    }

    #[test]
    fn ignores_other_sequences() {
        // DA2, DECSCUSR, XTMODKEYS query and a non-zero parameter.
        assert_eq!(matches(&[b"\x1b[>c\x1b[2 q\x1b[>4;1m\x1b[>1q\x1b[q"]), 0);
    }
}
