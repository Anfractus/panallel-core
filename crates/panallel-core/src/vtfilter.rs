//! Removes terminal queries from output sent to attached clients.
//!
//! Programs ask their terminal questions (where is the cursor, what are you,
//! what color is the background) and wait for the answer on their input. The
//! server's own screen answers every query, because it is the one terminal
//! that always exists and always has the right answer. If attached clients saw
//! the queries too, each of their terminals would answer as well, and the
//! extra answers would reach the program as if they were typed.
//!
//! The filter works on a byte stream: a sequence split across two chunks is
//! held back until it is complete. Anything that is not a query passes through
//! unchanged and in order.
//!
//! On the way it notes what the server itself acts on (see [`Signal`]): status
//! and resume reports, which are meant for the server and are removed too, the
//! start of a shell prompt and full resets, which pass through.

/// Longest OSC string held back to check for a query. Queries are short; a
/// longer string passes through as it arrives.
const MAX_HELD_STRING: usize = 4096;

#[derive(Debug, Default)]
pub struct QueryFilter {
    state: State,
    /// The sequence being held back, from its ESC.
    held: Vec<u8>,
    signals: Vec<Signal>,
}

/// Something in the output that the server acts on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Signal {
    /// An OSC 7501 status report: the text after `7501;`, and the length of
    /// the whole sequence from ESC to its terminator.
    Status { body: Vec<u8>, len: usize },
    /// `OSC 7501 ; ?`: the program asks whether status reports are supported.
    StatusQuery,
    /// An OSC 7577 resume report: the text after `7577;`. Only complete
    /// sequences are noted; one too long to hold passes through unread.
    Resume(Vec<u8>),
    /// `OSC 133 ; A`: the shell starts a new prompt.
    Prompt,
    /// `ESC c`: a full reset.
    Reset,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum State {
    #[default]
    Ground,
    Escape,
    Csi,
    /// OSC or DCS string, held back.
    Str(StrKind),
    /// ESC seen inside a held string: maybe the end (ESC \).
    StrEscape(StrKind),
    /// A string that is not a query, passed through until it ends.
    PassStr,
    PassStrEscape,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StrKind {
    Osc,
    Dcs,
}

impl QueryFilter {
    /// What the output seen so far asked of the server, oldest first.
    pub fn take_signals(&mut self) -> Vec<Signal> {
        std::mem::take(&mut self.signals)
    }

    /// Filters one chunk of output.
    pub fn filter(&mut self, input: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(input.len());
        for &b in input {
            self.step(b, &mut out);
        }
        out
    }

    fn step(&mut self, b: u8, out: &mut Vec<u8>) {
        match self.state {
            State::Ground => match b {
                0x1b => {
                    self.held.push(b);
                    self.state = State::Escape;
                }
                // ENQ asks for the answerback message.
                0x05 => {}
                _ => out.push(b),
            },
            State::Escape => {
                self.held.push(b);
                self.state = match b {
                    b'[' => State::Csi,
                    b']' => State::Str(StrKind::Osc),
                    b'P' => State::Str(StrKind::Dcs),
                    // ESC ESC: the first is complete on its own.
                    0x1b => {
                        out.push(0x1b);
                        self.held.clear();
                        self.held.push(0x1b);
                        State::Escape
                    }
                    _ => {
                        if b == b'c' {
                            self.signals.push(Signal::Reset);
                        }
                        self.flush(out);
                        State::Ground
                    }
                };
            }
            State::Csi => match b {
                // Parameters and intermediates.
                0x20..=0x3f => self.held.push(b),
                // Final byte.
                0x40..=0x7e => {
                    self.held.push(b);
                    if is_csi_query(&self.held[2..]) {
                        self.held.clear();
                    } else {
                        self.flush(out);
                    }
                    self.state = State::Ground;
                }
                // CAN and SUB cancel the sequence.
                0x18 | 0x1a => {
                    self.flush(out);
                    out.push(b);
                    self.state = State::Ground;
                }
                // A new sequence starts: the old one was broken.
                0x1b => {
                    self.flush(out);
                    self.held.push(b);
                    self.state = State::Escape;
                }
                // Terminals run other controls in the middle of a sequence.
                0x00..=0x1f => out.push(b),
                _ => {
                    self.flush(out);
                    out.push(b);
                    self.state = State::Ground;
                }
            },
            State::Str(kind) => match b {
                0x07 if kind == StrKind::Osc => {
                    self.held.push(b);
                    self.end_string(kind, out);
                }
                0x1b => {
                    self.held.push(b);
                    self.state = State::StrEscape(kind);
                }
                0x18 | 0x1a => {
                    self.flush(out);
                    out.push(b);
                    self.state = State::Ground;
                }
                _ => {
                    self.held.push(b);
                    if !self.may_be_query(kind) {
                        self.flush(out);
                        self.state = State::PassStr;
                    }
                }
            },
            State::StrEscape(kind) => {
                self.held.push(b);
                if b == b'\\' {
                    self.end_string(kind, out);
                } else {
                    // The string ended without a terminator; a new sequence began.
                    let last = self.held.pop();
                    self.held.pop();
                    self.flush(out);
                    self.held.push(0x1b);
                    self.state = State::Escape;
                    if let Some(last) = last {
                        self.step(last, out);
                    }
                }
            }
            State::PassStr => {
                out.push(b);
                match b {
                    0x07 | 0x18 | 0x1a => self.state = State::Ground,
                    0x1b => self.state = State::PassStrEscape,
                    _ => {}
                }
            }
            State::PassStrEscape => {
                if b == b'\\' {
                    out.push(b);
                    self.state = State::Ground;
                } else {
                    // ESC started a new sequence; it is already in `out`.
                    out.pop();
                    self.state = State::Ground;
                    self.step(0x1b, out);
                    self.step(b, out);
                }
            }
        }
    }

    /// Whether the held string could still turn out to be a query.
    fn may_be_query(&self, kind: StrKind) -> bool {
        let body = &self.held[2..];
        match kind {
            StrKind::Osc => body.len() <= MAX_HELD_STRING,
            // DECRQSS ($q) and XTGETTCAP (+q) are the DCS queries.
            StrKind::Dcs => body.len() < 2 || body.starts_with(b"$q") || body.starts_with(b"+q"),
        }
    }

    fn end_string(&mut self, kind: StrKind, out: &mut Vec<u8>) {
        let query = match kind {
            StrKind::Osc => {
                let body = string_body(&self.held);
                if let Some(report) = body.strip_prefix(b"7501;") {
                    self.signals.push(if report == b"?" {
                        Signal::StatusQuery
                    } else {
                        Signal::Status {
                            body: report.to_vec(),
                            len: self.held.len(),
                        }
                    });
                    true
                } else if let Some(report) = body.strip_prefix(b"7577;") {
                    // `?` is reserved and means nothing yet.
                    if report != b"?" {
                        self.signals.push(Signal::Resume(report.to_vec()));
                    }
                    true
                } else {
                    if body == b"133;A" || body.starts_with(b"133;A;") {
                        self.signals.push(Signal::Prompt);
                    }
                    is_osc_query(body)
                }
            }
            StrKind::Dcs => true,
        };
        if query {
            self.held.clear();
        } else {
            self.flush(out);
        }
        self.state = State::Ground;
    }

    fn flush(&mut self, out: &mut Vec<u8>) {
        out.append(&mut self.held);
    }
}

/// The text of a held OSC or DCS string, without its introducer and terminator.
fn string_body(held: &[u8]) -> &[u8] {
    let body = &held[2..];
    body.strip_suffix(b"\x1b\\")
        .or_else(|| body.strip_suffix(b"\x07"))
        .unwrap_or(body)
}

/// `seq` is everything after `ESC [`, up to and including the final byte.
fn is_csi_query(seq: &[u8]) -> bool {
    let Some((&last, rest)) = seq.split_last() else {
        return false;
    };
    let private = rest.first().copied().filter(|b| matches!(b, b'<'..=b'?'));
    let body = if private.is_some() { &rest[1..] } else { rest };
    let intermediates: Vec<u8> = body
        .iter()
        .copied()
        .filter(|b| (0x20..=0x2f).contains(b))
        .collect();
    let params = || {
        body.iter()
            .copied()
            .filter(|b| (0x30..=0x3f).contains(b))
            .collect::<Vec<u8>>()
    };
    match (last, private, intermediates.as_slice()) {
        // Device status reports, including cursor position.
        (b'n', _, []) => true,
        // Device attributes, primary, secondary and tertiary.
        (b'c', None | Some(b'>') | Some(b'='), []) => true,
        // Terminal version.
        (b'q', Some(b'>'), []) => true,
        // Mode reports.
        (b'p', _, [b'$']) => true,
        // Kitty keyboard flags.
        (b'u', Some(b'?'), []) => true,
        // Modifier key options.
        (b'm', Some(b'?'), []) => true,
        // Terminal parameters.
        (b'x', None, []) => true,
        // Window reports: state, position, sizes, title.
        (b't', None, []) => {
            let params = params();
            let first = params.split(|&b| b == b';').next().unwrap_or(&[]);
            matches!(
                first,
                b"11" | b"13" | b"14" | b"15" | b"16" | b"18" | b"19" | b"20" | b"21"
            )
        }
        _ => false,
    }
}

/// OSC queries put `?` where a value would go, such as `10;?` or `4;1;?`.
fn is_osc_query(body: &[u8]) -> bool {
    body.split(|&b| b == b';').skip(1).any(|part| part == b"?")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(chunks: &[&[u8]]) -> Vec<u8> {
        let mut filter = QueryFilter::default();
        chunks.iter().flat_map(|c| filter.filter(c)).collect()
    }

    #[test]
    fn plain_output_passes() {
        let text = "hello ğüşİ 🙂\r\n\x1b[1;31mred\x1b[0m \x1b[2J\x1b[?1049h\x1b[5 q".as_bytes();
        assert_eq!(run(&[text]), text);
    }

    #[test]
    fn queries_are_removed() {
        assert_eq!(run(&[b"a\x1b[6nb"]), b"ab");
        assert_eq!(
            run(&[b"\x1b[c\x1b[>c\x1b[>0q\x1b[?u\x1b[?2026$p\x1b[18t"]),
            b""
        );
        assert_eq!(run(&[b"x\x1b]11;?\x07y\x1b]4;1;?\x1b\\z"]), b"xyz");
        assert_eq!(run(&[b"\x1bP$qm\x1b\\\x1bP+q544e\x1b\\ok"]), b"ok");
        assert_eq!(run(&[b"a\x05b"]), b"ab");
    }

    #[test]
    fn commands_that_look_alike_pass() {
        // Cursor style, title push, kitty flag push, SGR, setting a color.
        let keep: &[u8] =
            b"\x1b[2 q\x1b[22t\x1b[>1u\x1b[38;5;1m\x1b]11;#000000\x07\x1b]0;title\x07";
        assert_eq!(run(&[keep]), keep);
    }

    #[test]
    fn sequences_split_across_chunks() {
        assert_eq!(run(&[b"a\x1b", b"[", b"6", b"nb"]), b"ab");
        assert_eq!(run(&[b"\x1b]10", b";?", b"\x1b", b"\\c"]), b"c");
        assert_eq!(run(&[b"\x1b[3", b"1mx"]), b"\x1b[31mx");
    }

    #[test]
    fn long_strings_pass_through() {
        let mut osc = b"\x1b]52;c;".to_vec();
        osc.extend(std::iter::repeat_n(b'A', MAX_HELD_STRING * 2));
        osc.push(0x07);
        let out = run(&[&osc[..100], &osc[100..], b"after"]);
        assert_eq!(&out[..osc.len()], &osc[..]);
        assert_eq!(&out[osc.len()..], b"after");
        let sixel = b"\x1bPq#0;2;0;0;0#0~~\x1b\\done";
        assert_eq!(run(&[sixel]), sixel);
    }

    #[test]
    fn signals_are_noted() {
        let mut filter = QueryFilter::default();
        let out = filter.filter(b"a\x1b]7501;state=working\x1b\\b\x1b]7501;?\x07");
        let out = [
            out,
            filter.filter(b"\x1b]133;A\x07$ \x1b]133;A;k=i\x1b\\\x1bcz"),
        ]
        .concat();
        // Status reports are for the server; prompts and resets pass through.
        assert_eq!(out, b"ab\x1b]133;A\x07$ \x1b]133;A;k=i\x1b\\\x1bcz");
        assert_eq!(
            filter.take_signals(),
            [
                Signal::Status {
                    body: b"state=working".to_vec(),
                    len: 22
                },
                Signal::StatusQuery,
                Signal::Prompt,
                Signal::Prompt,
                Signal::Reset,
            ]
        );
        assert!(filter.take_signals().is_empty());
        // A report split across chunks.
        assert_eq!(run(&[b"\x1b]75", b"01;state=done", b"\x07x"]), b"x");
        // Resume reports are for the server too.
        let out = filter.filter(b"a\x1b]7577;pid=1:mac=00\x1b\\b\x1b]7577;?\x07c");
        assert_eq!(out, b"abc");
        assert_eq!(
            filter.take_signals(),
            [Signal::Resume(b"pid=1:mac=00".to_vec())]
        );
        // A report cut short by another sequence is not complete, and not noted.
        filter.filter(b"\x1b]7577;pid=1\x1b[0m");
        assert!(filter.take_signals().is_empty());
        // Other OSC 133 marks are not prompts.
        filter.filter(b"\x1b]133;B\x07\x1b]133;C\x07");
        assert!(filter.take_signals().is_empty());
    }

    #[test]
    fn broken_sequences_do_not_swallow_output() {
        assert_eq!(run(&[b"\x1b[12\x1b[6nok"]), b"\x1b[12ok");
        assert_eq!(run(&[b"\x1b]0;t\x1b[6nok"]), b"\x1b]0;tok");
        assert_eq!(run(&[b"\x1b\x1b[6nok"]), b"\x1bok");
    }
}
