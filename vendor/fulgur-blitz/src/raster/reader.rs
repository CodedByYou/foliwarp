//! Splits page instructions into operators and their operands.
use super::fail;
use crate::error::Result;

pub(super) enum Item {
    Number(f32),
    Text(std::ops::Range<usize>),
}

/// The operands stay until the next operator is read.
pub(super) struct Reader<'a> {
    data: &'a [u8],
    at: usize,
    pub(super) numbers: Vec<f32>,
    pub(super) strings: Vec<u8>,
    /// Numbers and parts of `strings` in the order they came.
    pub(super) items: Vec<Item>,
    /// The last name, without its slash.
    pub(super) name: &'a [u8],
}

impl<'a> Reader<'a> {
    pub(super) fn new(data: &'a [u8]) -> Self {
        Self { data, at: 0, numbers: Vec::new(), strings: Vec::new(), items: Vec::new(), name: b"" }
    }

    /// Read up to the next operator.
    pub(super) fn next(&mut self) -> Result<Option<&'a str>> {
        self.numbers.clear();
        self.items.clear();
        self.strings.clear();
        let data = self.data;
        let end = |b: u8| matches!(b, b' ' | b'\n' | b'\r' | b'\t' | 0 | 12 | b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'/' | b'%');
        while let Some(&b) = data.get(self.at) {
            let from = self.at;
            match b {
                b' ' | b'\n' | b'\r' | b'\t' | 0 | 12 | b'[' | b']' => self.at += 1,
                b'(' => self.at = self.literal(from + 1)?,
                b'<' if data.get(from + 1) == Some(&b'<') => self.at = skip_dictionary(data, from)?,
                b'<' => self.at = self.hex(from + 1)?,
                b'%' => while data.get(self.at).is_some_and(|&b| b != b'\n') { self.at += 1 },
                b'/' => {
                    self.at += 1;
                    while data.get(self.at).is_some_and(|&b| !end(b)) { self.at += 1 }
                    self.name = &data[from + 1..self.at];
                }
                _ => {
                    while data.get(self.at).is_some_and(|&b| !end(b)) { self.at += 1 }
                    let word = std::str::from_utf8(&data[from..self.at]).map_err(fail)?;
                    if word.is_empty() { return Err(fail(format!("stray byte {b}"))) }
                    if !matches!(b, b'0'..=b'9' | b'+' | b'-' | b'.') { return Ok(Some(word)) }
                    let value = word.parse().map_err(|_| fail(format!("bad number {word}")))?;
                    self.numbers.push(value);
                    self.items.push(Item::Number(value));
                }
            }
        }
        Ok(None)
    }

    pub(super) fn take<const N: usize>(&self) -> Result<[f32; N]> {
        self.numbers.as_slice().try_into().map_err(|_| fail("wrong number of operands"))
    }

    fn literal(&mut self, mut i: usize) -> Result<usize> {
        let (from, mut depth) = (self.strings.len(), 1);
        loop {
            let b = *self.data.get(i).ok_or_else(|| fail("open string"))?;
            i += 1;
            match b {
                b'(' => depth += 1,
                b')' => {
                    depth -= 1;
                    if depth == 0 { break }
                }
                b'\\' => {
                    let e = *self.data.get(i).ok_or_else(|| fail("open string"))?;
                    i += 1;
                    let value = match e {
                        b'n' => b'\n', b'r' => b'\r', b't' => b'\t', b'b' => 8, b'f' => 12,
                        b'0'..=b'7' => {
                            let mut v = u32::from(e - b'0');
                            for _ in 0..2 {
                                match self.data.get(i) {
                                    Some(d @ b'0'..=b'7') => { v = v * 8 + u32::from(d - b'0'); i += 1 }
                                    _ => break,
                                }
                            }
                            v as u8
                        }
                        b'\n' => continue,
                        other => other,
                    };
                    self.strings.push(value);
                    continue;
                }
                _ => {}
            }
            self.strings.push(b);
        }
        self.items.push(Item::Text(from..self.strings.len()));
        Ok(i)
    }

    fn hex(&mut self, mut i: usize) -> Result<usize> {
        let (from, mut half) = (self.strings.len(), None);
        loop {
            let b = *self.data.get(i).ok_or_else(|| fail("open string"))?;
            i += 1;
            let digit = match b {
                b'>' => break,
                b'0'..=b'9' => b - b'0',
                b'a'..=b'f' => b - b'a' + 10,
                b'A'..=b'F' => b - b'A' + 10,
                _ => continue,
            };
            match half.take() {
                Some(high) => self.strings.push(high << 4 | digit),
                None => half = Some(digit),
            }
        }
        if let Some(high) = half { self.strings.push(high << 4) }
        self.items.push(Item::Text(from..self.strings.len()));
        Ok(i)
    }
}

fn skip_dictionary(data: &[u8], mut i: usize) -> Result<usize> {
    let mut depth = 0;
    while i < data.len() {
        match &data[i..data.len().min(i + 2)] {
            b"<<" => { depth += 1; i += 2 }
            b">>" => {
                depth -= 1;
                i += 2;
                if depth == 0 { return Ok(i) }
            }
            [b'(', ..] => {
                let mut open = 0;
                loop {
                    match data.get(i) {
                        Some(b'\\') => i += 1,
                        Some(b'(') => open += 1,
                        Some(b')') => open -= 1,
                        Some(_) => {}
                        None => return Err(fail("open string")),
                    }
                    i += 1;
                    if open == 0 { break }
                }
            }
            _ => i += 1,
        }
    }
    Err(fail("open dictionary"))
}
