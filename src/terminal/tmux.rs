//! Unwrap tmux's DCS transport before the PTY's terminal and side parsers see it.

use memchr::{memchr, memchr3, memmem};

const PREFIX: &[u8] = b"\x1bPtmux;";
// A frame fits in a terminal worker read budget. Large transfers use multiple frames.
const MAX_BODY_BYTES: usize = 64 * 1024;
const MAX_NESTING: usize = 4;

#[derive(Debug, Default)]
pub(super) struct Passthrough {
    state: State,
    body: Vec<u8>,
}

#[derive(Clone, Copy, Debug, Default)]
enum State {
    #[default]
    Text,
    Prefix(usize),
    String {
        osc: bool,
        escape: bool,
    },
    Body {
        valid: bool,
        escape: bool,
    },
}

impl Passthrough {
    /// Forward ordinary spans and complete, unescaped tmux payloads in order.
    pub(super) fn push(&mut self, bytes: &[u8], mut emit: impl FnMut(&[u8])) {
        self.scan(bytes, 0, &mut emit);
    }

    fn scan(&mut self, mut bytes: &[u8], depth: usize, emit: &mut impl FnMut(&[u8])) {
        // Keep a whole ordinary span together, including CSI, so vvte can dispatch it in bulk.
        let mut ordinary = 0;
        while ordinary < bytes.len() {
            match self.state {
                State::Text => {
                    let Some(at) = memchr(0x1b, &bytes[ordinary..]).map(|i| ordinary + i) else {
                        break;
                    };
                    let rest = &bytes[at..];
                    if rest.starts_with(PREFIX) {
                        emit_nonempty(emit, &bytes[..at]);
                        bytes = &rest[PREFIX.len()..];
                        ordinary = 0;
                        self.state = State::Body { valid: depth < MAX_NESTING, escape: false };
                    } else if PREFIX.starts_with(rest) {
                        emit_nonempty(emit, &bytes[..at]);
                        self.state = State::Prefix(rest.len());
                        return;
                    } else {
                        ordinary = at + 1;
                        self.enter_string(rest[1]);
                    }
                },
                State::Prefix(len) => {
                    let tail = &PREFIX[len..];
                    let matched = tail.iter().zip(bytes).take_while(|(a, b)| *a == *b).count();
                    if matched == tail.len() {
                        bytes = &bytes[matched..];
                        self.state = State::Body { valid: depth < MAX_NESTING, escape: false };
                    } else if matched == bytes.len() {
                        self.state = State::Prefix(len + matched);
                        return;
                    } else {
                        let total = len + matched;
                        self.state = State::Text;
                        emit(&PREFIX[..total]);
                        bytes = &bytes[matched..];
                        if total >= 2 {
                            self.enter_string(b'P');
                        } else if bytes[0] != 0x1b {
                            self.enter_string(bytes[0]);
                            ordinary = 1;
                        }
                    }
                },
                State::String { osc, escape: true } => {
                    let byte = bytes[ordinary];
                    if byte == b'\\' || matches!(byte, 0x18 | 0x1a) || (osc && byte == 0x07) {
                        self.state = State::Text;
                    } else {
                        self.state = State::String { osc, escape: byte == 0x1b };
                    }
                    ordinary += 1;
                },
                State::String { osc, escape: false } => {
                    let tail = &bytes[ordinary..];
                    let end = if osc {
                        memchr3(0x1b, 0x18, 0x1a, tail).map_or_else(
                            || memchr(0x07, tail),
                            |i| Some(memchr(0x07, &tail[..i]).unwrap_or(i)),
                        )
                    } else {
                        memchr3(0x1b, 0x18, 0x1a, tail)
                    };
                    let Some(end) = end else { break };
                    self.state = if tail[end] == 0x1b {
                        State::String { osc, escape: true }
                    } else {
                        State::Text
                    };
                    ordinary += end + 1;
                },
                State::Body { valid, escape: false } => {
                    let end = memchr3(0x1b, 0x18, 0x1a, bytes).unwrap_or(bytes.len());
                    let valid = self.append(&bytes[..end], valid);
                    match bytes.get(end) {
                        Some(0x1b) => {
                            bytes = &bytes[end + 1..];
                            self.state = State::Body { valid, escape: true };
                        },
                        Some(_) => {
                            bytes = &bytes[end + 1..];
                            self.body.clear();
                            self.state = State::Text;
                        },
                        None => {
                            self.state = State::Body { valid, escape: false };
                            return;
                        },
                    }
                },
                State::Body { valid, escape: true } => {
                    let byte = bytes[0];
                    bytes = &bytes[1..];
                    match byte {
                        b'\\' => {
                            self.state = State::Text;
                            if valid {
                                // A nested tmux transport does not get a new authority or a larger
                                // buffer. Its contents enter the same PTY path as this layer.
                                if memmem::find(&self.body, PREFIX).is_some() {
                                    Self::default().scan(&self.body, depth + 1, emit);
                                } else {
                                    emit_nonempty(emit, &self.body);
                                }
                            }
                            self.body.clear();
                        },
                        0x1b => {
                            let valid = self.append(b"\x1b", valid);
                            self.state = State::Body { valid, escape: false };
                        },
                        0x18 | 0x1a => {
                            self.body.clear();
                            self.state = State::Text;
                        },
                        _ => {
                            self.body.clear();
                            self.state = State::Body { valid: false, escape: false };
                        },
                    }
                },
            }
        }
        if !matches!(self.state, State::Body { .. }) {
            emit_nonempty(emit, bytes);
        }
    }

    fn enter_string(&mut self, introducer: u8) {
        if matches!(introducer, b']' | b'P' | b'_' | b'^' | b'X') {
            self.state = State::String { osc: introducer == b']', escape: false };
        }
    }

    fn append(&mut self, bytes: &[u8], valid: bool) -> bool {
        if valid && bytes.len() <= MAX_BODY_BYTES - self.body.len() {
            let required = self.body.len() + bytes.len();
            if required > self.body.capacity() {
                let capacity = required.next_power_of_two();
                self.body.reserve_exact(capacity - self.body.len());
            }
            self.body.extend_from_slice(bytes);
            true
        } else {
            self.body.clear();
            false
        }
    }
}

fn emit_nonempty(emit: &mut impl FnMut(&[u8]), bytes: &[u8]) {
    if !bytes.is_empty() {
        emit(bytes);
    }
}

#[cfg(test)]
pub(super) fn wrap(payload: &[u8]) -> Vec<u8> {
    let mut bytes = PREFIX.to_vec();
    for &byte in payload {
        if byte == 0x1b {
            bytes.push(byte);
        }
        bytes.push(byte);
    }
    bytes.extend_from_slice(b"\x1b\\");
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrapped_stream_is_decoded_in_order_at_every_read_split() {
        let payload = b"\x1b[>q\x1bP$qm\x1b\\\x1b]2;title\x1b\\";
        let input = [b"before".as_slice(), &wrap(&wrap(payload)), b"after"].concat();
        let expected = [b"before".as_slice(), payload, b"after"].concat();
        for split in 0..=input.len() {
            let mut scanner = Passthrough::default();
            let mut output = Vec::new();
            scanner.push(&input[..split], |bytes| output.extend_from_slice(bytes));
            scanner.push(&input[split..], |bytes| output.extend_from_slice(bytes));
            assert_eq!(output, expected, "split={split}");
        }
    }

    #[test]
    fn ordinary_strings_and_partial_prefixes_pass_through_unchanged() {
        let input = b"abc\x1b\x1b[31m\x1bP$q q\x1b\\\x1bPtmuxX\x1b\\\x1b]0;nested\x1bPtmux;ignored\x1b\\end";
        for split in 0..=input.len() {
            let mut scanner = Passthrough::default();
            let mut output = Vec::new();
            scanner.push(&input[..split], |bytes| output.extend_from_slice(bytes));
            scanner.push(&input[split..], |bytes| output.extend_from_slice(bytes));
            assert_eq!(output, input, "split={split}");
        }
    }

    #[test]
    fn rejected_frames_do_not_replay_partial_payloads() {
        let oversize = wrap(&vec![b'x'; MAX_BODY_BYTES + 1]);
        let malformed = b"\x1bPtmux;ignored\x1b[31m\x1b\\";
        let cancelled = b"\x1bPtmux;ignored\x18";
        let input = [&oversize[..], malformed, cancelled, b"after"].concat();

        let mut scanner = Passthrough::default();
        let mut output = Vec::new();
        for chunk in input.chunks(63) {
            scanner.push(chunk, |bytes| output.extend_from_slice(bytes));
        }
        assert_eq!(output, b"after");
        assert!(scanner.body.capacity() <= MAX_BODY_BYTES);
    }
}
