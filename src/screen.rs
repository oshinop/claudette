use std::collections::BTreeMap;

const ESC: u8 = 0x1b;
const LONGEST_SEQUENCE: usize = 64;
const ON_BY_DEFAULT: [u16; 2] = [7, 25];

const INTERRUPT_KEYS: [&[u8]; 3] = [b"\x03", b"\x1b[99;5u", b"\x1b[27;5;99~"];
const SUSPEND_KEYS: [&[u8]; 3] = [b"\x1a", b"\x1b[122;5u", b"\x1b[27;5;122~"];

#[derive(Default)]
pub struct Modes {
    private: BTreeMap<u16, bool>,
    keyboard_pushes: usize,
    other_keys: bool,
    sequence: Option<Vec<u8>>,
}

impl Modes {
    pub fn follow(&mut self, output: &[u8]) {
        for &byte in output {
            match self.sequence.as_mut() {
                None if byte == ESC => self.sequence = Some(vec![]),
                None => {}
                Some(sequence) if sequence.is_empty() => {
                    if byte == b'[' {
                        sequence.push(byte);
                    } else {
                        self.sequence = (byte == ESC).then(Vec::new);
                    }
                }
                Some(sequence) if (0x40..=0x7e).contains(&byte) => {
                    let parameters = String::from_utf8_lossy(&sequence[1..]).into_owned();
                    self.sequence = None;
                    self.apply(&parameters, byte);
                }
                Some(sequence) if byte == ESC || sequence.len() >= LONGEST_SEQUENCE => self.sequence = (byte == ESC).then(Vec::new),
                Some(sequence) => sequence.push(byte),
            }
        }
    }

    fn apply(&mut self, parameters: &str, last: u8) {
        let numbers = |text: &str| text.split(';').filter_map(|n| n.parse::<u16>().ok()).collect::<Vec<u16>>();
        match (parameters.as_bytes().first(), last) {
            (Some(b'?'), b'h' | b'l') => {
                for mode in numbers(&parameters[1..]) {
                    self.private.insert(mode, last == b'h');
                }
            }
            (Some(b'>'), b'u') => self.keyboard_pushes += 1,
            (Some(b'<'), b'u') => {
                let pops = numbers(&parameters[1..]).first().copied().unwrap_or(1);
                self.keyboard_pushes = self.keyboard_pushes.saturating_sub(usize::from(pops));
            }
            (Some(b'>'), b'm') => {
                if let [4, rest @ ..] = numbers(&parameters[1..]).as_slice() {
                    self.other_keys = rest.first().is_some_and(|level| *level > 0);
                }
            }
            _ => {}
        }
    }

    pub fn restore(&self) -> Vec<u8> {
        let mut out = String::new();
        for (&mode, &on) in &self.private {
            let default = ON_BY_DEFAULT.contains(&mode);
            if on != default {
                out.push_str(&format!("\x1b[?{mode}{}", if default { 'h' } else { 'l' }));
            }
        }
        out.push_str(&"\x1b[<u".repeat(self.keyboard_pushes));
        if self.other_keys {
            out.push_str("\x1b[>4m");
        }
        out.into_bytes()
    }

    pub fn plain(&self) -> bool {
        self.restore().is_empty()
    }
}

fn without(input: &[u8], keys: &[&[u8]]) -> (Vec<u8>, usize) {
    let (mut kept, mut found, mut at) = (Vec::with_capacity(input.len()), 0, 0);
    while at < input.len() {
        match keys.iter().find(|key| input[at..].starts_with(key)) {
            Some(key) => {
                found += 1;
                at += key.len();
            }
            None => {
                kept.push(input[at]);
                at += 1;
            }
        }
    }
    (kept, found)
}

pub fn without_interrupts(input: &[u8]) -> (Vec<u8>, usize) {
    without(input, &INTERRUPT_KEYS)
}

pub fn has_suspend_key(input: &[u8]) -> bool {
    without(input, &SUSPEND_KEYS).1 > 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_an_interface_switched_on_is_switched_back_and_a_torn_down_one_needs_nothing() {
        let mut modes = Modes::default();
        assert!(modes.plain());
        modes.follow(b"\x1b[?1049h\x1b[?1000h\x1b[?1006h\x1b[?2004h\x1b[?25l\x1b[>1u\x1b[>4;2mhello \x1b[1mbold\x1b[22m");
        assert_eq!(String::from_utf8(modes.restore()).unwrap(), "\x1b[?25h\x1b[?1000l\x1b[?1006l\x1b[?1049l\x1b[?2004l\x1b[<u\x1b[>4m");
        modes.follow(b"\x1b[?1000;1006l\x1b[?2004l\x1b[<u\x1b[>4m\x1b[?1049l\x1b[?25h");
        assert!(modes.plain());
    }

    #[test]
    fn a_sequence_cut_between_two_chunks_still_counts() {
        let mut modes = Modes::default();
        modes.follow(b"text\x1b");
        modes.follow(b"[?10");
        modes.follow(b"49h");
        assert_eq!(modes.restore(), b"\x1b[?1049l");
        modes.follow(b"\x1b]0;a title with [?25l inside\x07\x1b[?25l");
        assert_eq!(modes.restore(), b"\x1b[?25h\x1b[?1049l");
    }

    #[test]
    fn interrupt_and_suspend_keys_are_found_in_each_encoding() {
        assert_eq!(without_interrupts(b"ab\x03c\x1b[99;5u\x1b[27;5;99~d"), (b"abcd".to_vec(), 3));
        assert_eq!(without_interrupts(b"plain \x1b[A"), (b"plain \x1b[A".to_vec(), 0));
        assert!(has_suspend_key(b"x\x1a") && has_suspend_key(b"\x1b[122;5u") && has_suspend_key(b"\x1b[27;5;122~"));
        assert!(!has_suspend_key(b"z\x03"));
    }
}
