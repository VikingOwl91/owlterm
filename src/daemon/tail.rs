//! Remembers what a program has started to send and not finished: part of
//! an escape sequence or of a character. vte keeps that to itself, so a
//! daemon that replaces itself hands these bytes on, and the next one
//! starts by reading them.

const BEL: u8 = 0x07;
const CAN: u8 = 0x18;
const SUB: u8 = 0x1a;
const ESC: u8 = 0x1b;

/// No sequence but OSC, which `osc::Limit` keeps short, has a use for more.
const MAX: usize = 1024;

/// Where vte is, as far as it matters for what has to be read again.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum State {
    #[default]
    Text,
    Escape,
    /// `ESC` and what comes before its last byte, like `(`.
    EscapeIntermediate,
    Csi,
    Osc,
    DcsStart,
    DcsParams,
    DcsIntermediate,
    /// Past the start of a DCS, in what it carries.
    DcsBody,
    /// Until the next ESC nothing counts: SOS, PM, APC, a malformed DCS.
    Ignored,
}

#[derive(Default)]
pub struct Tail {
    state: State,
    held: Vec<u8>,
}

impl Tail {
    /// The unfinished end of all that was followed. Read by a fresh parser
    /// it does nothing yet, but takes it to where this stream is.
    pub fn held(&self) -> &[u8] {
        &self.held
    }

    /// Follows `bytes`, which go to vte as well.
    pub fn follow(&mut self, bytes: &[u8]) {
        let mut rest = bytes;
        // Whatever came before, ESC starts anew.
        if let Some(at) = memchr::memrchr(ESC, bytes) {
            self.finish();
            self.state = State::Escape;
            self.held.push(ESC);
            rest = &bytes[at + 1..];
        }
        while self.state != State::Text
            && let Some((byte, after)) = rest.split_first()
        {
            self.step(*byte);
            rest = after;
        }
        if self.state == State::Text {
            self.hold_character(rest);
        }
    }

    fn finish(&mut self) {
        self.state = State::Text;
        self.held.clear();
        // A copy can be large, and the next one is a while away.
        self.held.shrink_to(MAX);
    }

    /// One byte of a sequence. Only what vte remembers is held: control
    /// characters in between it has carried out already.
    fn step(&mut self, byte: u8) {
        use State::*;
        let next = match (self.state, byte) {
            (_, CAN | SUB) | (Osc, BEL) | (DcsBody, 0x9c) => return self.finish(),
            (Ignored | DcsBody, _) | (_, ..b' ') => return,
            (Osc, _) => Osc,
            (_, 0x7f..) => return,
            (Escape, b'[') => Csi,
            (Escape, b']') => Osc,
            (Escape, b'P') => DcsStart,
            (Escape, b'X' | b'^' | b'_') => Ignored,
            (Escape | EscapeIntermediate, b' '..=b'/') => EscapeIntermediate,
            (Escape | EscapeIntermediate, _) | (Csi, b'@'..) => return self.finish(),
            (Csi, _) => Csi,
            (DcsStart | DcsParams | DcsIntermediate, b'@'..) => DcsBody,
            (DcsStart | DcsParams | DcsIntermediate, b' '..=b'/') => DcsIntermediate,
            (DcsIntermediate, _) | (DcsParams, b'<'..) => Ignored,
            (DcsStart | DcsParams, _) => DcsParams,
            (Text, _) => return,
        };
        self.state = next;
        if next == Osc || self.held.len() < MAX {
            self.held.push(byte);
        }
    }

    /// Holds the start of a character `text` ends in. Between sequences
    /// nothing else is held.
    fn hold_character(&mut self, text: &[u8]) {
        // At most three bytes: the fourth ends the longest.
        self.held
            .extend_from_slice(&text[text.len().saturating_sub(3)..]);
        let unfinished = |bytes: &[u8]| {
            std::str::from_utf8(bytes)
                .is_err_and(|e| e.valid_up_to() == 0 && e.error_len().is_none())
        };
        let start = (0..self.held.len()).find(|&i| unfinished(&self.held[i..]));
        self.held.drain(..start.unwrap_or(self.held.len()));
    }
}

#[cfg(test)]
mod tests {
    use super::super::osc::tests::Log;
    use super::*;
    use alacritty_terminal::vte::Parser;

    #[test]
    fn a_fresh_parser_goes_on_from_what_is_held() {
        // What starts, ends or is part of a sequence or a character.
        let alphabet = b"\x1b\x1b\x1b\x1b[[]]PP\x07\x18\x1a\\X^_ /0;:?<mqab@~(\n\x7f\x9c\xc3\xa4\xe2\x94\x80\xf0\x9f\xa6\x89";
        let mut state = 11u32;
        let mut random = |below: usize| {
            state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (state >> 16) as usize % below
        };
        let mut held = 0;
        for _ in 0..100_000 {
            let any = (0..30).map(|_| alphabet[random(alphabet.len())]);
            let bytes: Vec<u8> = any.chain([BEL]).collect();
            // Followed in two parts, then handed on. vte gets it whole: 0.15
            // can lose a byte after a character that comes in two.
            let (read, later) = bytes.split_at(random(bytes.len()));
            let (first, second) = read.split_at(random(read.len() + 1));
            let (mut parser, mut tail) = (Parser::new(), Tail::default());
            parser.advance(&mut Log::default(), read);
            tail.follow(first);
            tail.follow(second);
            let (mut fresh, mut events) = (Parser::new(), Log::default());
            fresh.advance(&mut events, tail.held());
            let context = format!("{first:x?} {second:x?} | {later:x?}: {:x?}", tail.held());
            assert_eq!(events.0, [], "{context}");
            held += usize::from(!tail.held().is_empty());

            let mut expected = Log::default();
            parser.advance(&mut expected, later);
            fresh.advance(&mut events, later);
            assert_eq!(events.0, expected.0, "{context}");
        }
        assert!(held > 10_000, "{held}");
    }

    #[test]
    fn what_is_held_stays_short() {
        for start in ["\x1b[", "\x1bP", "\x1bPq", "\x1b_", "\x1b(", ""] {
            let mut tail = Tail::default();
            tail.follow(start.as_bytes());
            for _ in 0..1000 {
                tail.follow(&[b'1'; 100]);
            }
            assert!(tail.held().len() <= MAX, "{start:?}");
        }
    }
}
