//! A bounded, seekable source for regular tables. Keep only the row index,
//! style IDs and probe candidates between the scan and page replay.
use super::{BLANK, Scan};
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
    str,
};

const CHUNK: usize = 64 * 1024;
impl Scan<'static> {
    pub(crate) fn from_file(mut file: &File, len: usize) -> Option<Self> {
        if !(2 * CHUNK..=u32::MAX as usize).contains(&len) {
            return None;
        }
        file.rewind().ok()?;
        let mut buf = vec![0; CHUNK];
        file.read_exact(&mut buf).ok()?;
        let origin = buf.windows(7).position(|t| t == b"<tbody>")? + 7;
        let prefix = str::from_utf8(&buf[..origin - 7]).ok()?.to_owned();
        // Asset registration needs the original document. Without full markup
        // we also cannot prove class selectors unused. Keep all such rules.
        if prefix.to_ascii_lowercase().contains("<img") || prefix.contains("data:image") {
            return None;
        }
        // An equals sign conservatively marks attributes as possible in
        // without_unused_rules, even when later chunks have not been read.
        let row_paint = Self::check_prefix(&prefix, "=")?;
        let mut probes = [(0, 0); 32];
        let mut styles = Vec::new();
        let mut kinds = Vec::new();
        let mut ends = vec![0u32];
        let mut used = CHUNK - origin;
        buf.copy_within(origin.., 0);
        let mut remaining = len - CHUNK;
        let suffix = loop {
            let n = remaining.min(CHUNK - used);
            file.read_exact(&mut buf[used..used + n]).ok()?;
            remaining -= n;
            used += n;
            // Split on markup, never an arbitrary byte inside a UTF-8 scalar.
            let Some(stop) = buf[..used]
                .windows(5)
                .rposition(|t| t == b"</tr>")
                .map(|i| i + 5)
            else {
                if remaining != 0 || used == CHUNK {
                    return None;
                }
                break str::from_utf8(&buf[..used])
                    .ok()?
                    .trim_start_matches(BLANK)
                    .strip_prefix("</tbody>")?
                    .to_owned();
            };
            let rows = str::from_utf8(&buf[..stop]).ok()?;
            let batch = Self::batch(rows, &mut probes, kinds.len())?;
            if *batch.ends.last()? as usize != stop
                || batch.trimmed && prefix.contains("white-space")
            {
                return None;
            }
            let mut ids = [0; 32];
            for (id, (row, cells)) in batch.styles.into_iter().enumerate() {
                let key = (
                    row.to_owned(),
                    cells
                        .into_iter()
                        .map(|(attr, empty)| (attr.to_owned(), empty))
                        .collect::<Vec<_>>(),
                );
                if styles
                    .first()
                    .is_some_and(|s: &(String, Vec<(String, bool)>)| s.1.len() != key.1.len())
                {
                    return None;
                }
                let idx = styles.iter().position(|s| *s == key).unwrap_or_else(|| {
                    styles.push(key);
                    styles.len() - 1
                });
                if idx >= ids.len() {
                    return None;
                }
                ids[id] = idx as u8;
            }
            kinds.extend(batch.kinds.into_iter().map(|k| ids[k as usize]));
            let offset = *ends.last()?;
            ends.extend(batch.ends.into_iter().skip(1).map(|v| v + offset));
            buf.copy_within(stop..used, 0);
            used -= stop;
        };
        if kinds.len() < 192 {
            return None;
        }
        let (foot, following) = Self::check_suffix(&suffix)?;
        Some(Self {
            prefix: prefix.into(),
            body: "",
            source: "",
            suffix: suffix.into(),
            cols: styles.first()?.1.len(),
            kinds,
            ends,
            probes,
            row_paint,
            foot,
            following,
        })
    }
}

pub(super) struct Window<'a> {
    file: &'a File,
    ends: &'a [u32],
    origin: usize,
    buf: Vec<u8>,
    pos: Option<usize>,
}

impl<'a> Window<'a> {
    pub(super) fn new(file: &'a File, ends: &'a [u32], origin: usize) -> Self {
        Self {
            file,
            ends,
            origin,
            buf: Vec::new(),
            pos: None,
        }
    }
    pub(super) fn end(&self, first: usize) -> usize {
        let limit = self.ends[first].saturating_add(CHUNK as u32);
        self.ends.partition_point(|&v| v <= limit) - 1
    }
    pub(super) fn rows(&mut self, first: usize, end: usize) -> Option<&str> {
        let start = self.origin + *self.ends.get(first)? as usize;
        let stop = self.origin + *self.ends.get(end)? as usize;
        let len = stop.checked_sub(start)?;
        if len > CHUNK * 2 {
            return None;
        }
        if self.pos != Some(start) {
            self.file.seek(SeekFrom::Start(start as u64)).ok()?;
        }
        self.buf.resize(len, 0);
        self.file.read_exact(&mut self.buf).ok()?;
        self.pos = Some(stop);
        str::from_utf8(&self.buf).ok()
    }
}
