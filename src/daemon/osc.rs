//! Keeps OSC sequences (`ESC ]` up to BEL or ESC) to a length. vte stores
//! one until it ends, however long, so a program that never ends it would
//! fill the daemon's memory.

const BEL: u8 = 0x07;
const CAN: u8 = 0x18;
const SUB: u8 = 0x1a;
const ESC: u8 = 0x1b;

/// Follows the bytes on their way to vte as far as it takes to know where
/// an OSC sequence starts and ends.
pub struct Limit {
    max: usize,
    state: State,
}

#[derive(Clone, Copy)]
enum State {
    Outside,
    /// After an ESC.
    Escape,
    /// In a sequence, of which vte has stored this many bytes.
    Inside(usize),
    /// In the rest of one that was too long.
    Skipping,
}

impl Limit {
    pub fn new(max: usize) -> Limit {
        Limit {
            max,
            state: State::Outside,
        }
    }

    /// Whether what comes next is the rest of a sequence that was cut.
    pub fn skipping(&self) -> bool {
        matches!(self.state, State::Skipping)
    }

    /// Hands `bytes` on to `feed`, without what a sequence has past the
    /// limit. It ends there for vte, cut short.
    pub fn pass(&mut self, bytes: &[u8], mut feed: impl FnMut(&[u8])) {
        // Where what is not handed on yet starts.
        let mut from = 0;
        let mut i = 0;
        while i < bytes.len() {
            self.state = match (self.state, bytes[i]) {
                (State::Outside, _) => match memchr::memchr(ESC, &bytes[i..]) {
                    Some(n) => {
                        i += n;
                        State::Escape
                    }
                    None => break,
                },
                (State::Escape, b']') => State::Inside(0),
                // Any other sequence. vte stays here at what starts none.
                (State::Escape, CAN | SUB | b' '..=b'~') => State::Outside,
                (State::Escape, _) => State::Escape,
                (State::Inside(_), ESC) => State::Escape,
                (State::Inside(_), BEL | CAN | SUB) => State::Outside,
                // Control characters are not stored.
                (State::Inside(stored), ..b' ') => State::Inside(stored),
                (State::Inside(stored), _) if stored < self.max => State::Inside(stored + 1),
                (State::Inside(_), _) => {
                    feed(&bytes[from..i]);
                    feed(&[CAN]);
                    State::Skipping
                }
                (State::Skipping, ESC) => {
                    from = i;
                    State::Escape
                }
                (State::Skipping, BEL | CAN | SUB) => {
                    from = i + 1;
                    State::Outside
                }
                (State::Skipping, _) => State::Skipping,
            };
            i += 1;
        }
        if !matches!(self.state, State::Skipping) {
            feed(&bytes[from..]);
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use alacritty_terminal::vte::{Params, Parser, Perform};

    #[derive(Debug, Clone, PartialEq)]
    pub enum Event {
        Print(char),
        Execute(u8),
        Osc(Vec<u8>),
        Esc(Vec<u8>, u8),
        Csi(Vec<Vec<u16>>, Vec<u8>, char),
        Dcs(u8),
    }

    /// What a parser makes of its input.
    #[derive(Default)]
    pub struct Log(pub Vec<Event>);

    impl Perform for Log {
        fn print(&mut self, c: char) {
            self.0.push(Event::Print(c));
        }
        fn execute(&mut self, byte: u8) {
            // How a sequence is cut short or cancelled: the one byte that
            // differs on purpose.
            if !matches!(byte, CAN | SUB) {
                self.0.push(Event::Execute(byte));
            }
        }
        fn osc_dispatch(&mut self, params: &[&[u8]], _bell: bool) {
            self.0.push(Event::Osc(params.join(&b';')));
        }
        fn esc_dispatch(&mut self, intermediates: &[u8], _: bool, byte: u8) {
            self.0.push(Event::Esc(intermediates.into(), byte));
        }
        fn csi_dispatch(&mut self, params: &Params, intermediates: &[u8], _: bool, last: char) {
            let params = params.iter().map(<[u16]>::to_vec).collect();
            self.0.push(Event::Csi(params, intermediates.into(), last));
        }
        fn put(&mut self, byte: u8) {
            self.0.push(Event::Dcs(byte));
        }
    }

    /// What vte makes of `chunks`, and how many bytes it was given.
    fn parsed(max: usize, chunks: &[&[u8]]) -> (Vec<Event>, usize) {
        let (mut limit, mut parser, mut log) = (Limit::new(max), Parser::new(), Log::default());
        let mut given = 0;
        for chunk in chunks {
            limit.pass(chunk, |bytes| {
                given += bytes.len();
                parser.advance(&mut log, bytes);
            });
        }
        (log.0, given)
    }

    #[test]
    fn only_what_is_too_long_is_cut() {
        const MAX: usize = 6;
        // What starts, ends or looks like a sequence, and what does not.
        let alphabet = b"\x1b\x1b\x1b]]]\x07\x18\x1a\\[PX^_ 0;;mqab\x01\n\x7f\x9c\x9d\xc3\xa4";
        let mut state = 7u32;
        let mut random = |below: usize| {
            state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (state >> 16) as usize % below
        };
        let (mut cut, mut whole) = (0, 0);
        for _ in 0..20_000 {
            let mut bytes: Vec<u8> = (0..40).map(|_| alphabet[random(alphabet.len())]).collect();
            // Ends what is open: cut short, it would have ended before.
            bytes.push(BEL);
            let (a, b) = bytes.split_at(random(bytes.len()));
            let (mut expected, given) = parsed(usize::MAX, &[a, b]);
            assert_eq!(given, bytes.len());
            for event in &mut expected {
                let Event::Osc(text) = event else { continue };
                *(if text.len() > MAX {
                    &mut cut
                } else {
                    &mut whole
                }) += 1;
                text.truncate(MAX);
            }
            assert_eq!(parsed(MAX, &[a, b]).0, expected, "{bytes:?}");
        }
        assert!(cut > 1000 && whole > 1000, "{cut} cut, {whole} whole");
    }

    #[test]
    fn one_that_never_ends_is_not_handed_on() {
        let start: &[u8] = b"\x1b]0;";
        let text = [b'x'; 1000];
        let mut chunks = vec![start];
        chunks.extend(std::iter::repeat_n(&text[..], 100));
        let (events, given) = parsed(5000, &chunks);
        assert_eq!(events.len(), 1);
        assert!(given < 5010, "{given}");
        // What ends it at last goes with it, and all is well again.
        chunks.push(b"x\x07after\x1b]0;b\x1b\\");
        let (events, _) = parsed(5000, &chunks);
        let after: Vec<Event> = "after".chars().map(Event::Print).collect();
        assert_eq!(events[1..6], after);
        assert_eq!(
            events[6..],
            [Event::Osc(b"0;b".into()), Event::Esc(vec![], b'\\')]
        );
    }
}
