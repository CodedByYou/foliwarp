//! Reduce an embedded TrueType program to the tables a PDF reader needs.
//!
//! ISO 32000 asks for `glyf`, `head`, `hhea`, `hmtx`, `loca` and `maxp`, plus
//! `cvt `, `fpgm` and `prep` where glyph instructions use them. Quartz draws
//! some small text differently without `post`, so that stays as well.

fn u16_at(data: &[u8], at: usize) -> Option<usize> {
    Some(u16::from_be_bytes(data.get(at..at + 2)?.try_into().ok()?) as usize)
}

fn u32_at(data: &[u8], at: usize) -> Option<usize> {
    Some(u32::from_be_bytes(data.get(at..at + 4)?.try_into().ok()?) as usize)
}

fn checksum(data: &[u8]) -> u32 {
    data.chunks(4).fold(0u32, |sum, c| {
        let mut word = [0; 4];
        word[..c.len()].copy_from_slice(c);
        sum.wrapping_add(u32::from_be_bytes(word))
    })
}

/// Returns `None` for a program without `glyf` outlines or of unexpected shape.
pub(crate) fn slim(data: &[u8]) -> Option<Vec<u8>> {
    let count = u16_at(data, 4)?;
    let table = |tag: &[u8; 4]| {
        (0..count).map(|i| 12 + 16 * i).find(|&r| data.get(r..r + 4) == Some(tag)).and_then(|r| {
            let start = u32_at(data, r + 8)?;
            data.get(start..start + u32_at(data, r + 12)?)
        })
    };
    let mut tables = Vec::with_capacity(10);
    // The order of the directory, which is sorted by tag.
    for tag in [b"cvt ", b"fpgm", b"glyf", b"head", b"hhea", b"hmtx", b"loca", b"maxp", b"post", b"prep"] {
        match table(tag) {
            Some(bytes) => tables.push((tag, bytes)),
            None if matches!(tag, b"cvt " | b"fpgm" | b"post" | b"prep") => {}
            None => return None,
        }
    }

    let n = tables.len() as u16;
    let power = n.ilog2() as u16;
    let mut out = Vec::with_capacity(data.len());
    out.extend_from_slice(data.get(..4)?);
    for v in [n, 16 << power, power, 16 * n - (16 << power)] {
        out.extend_from_slice(&v.to_be_bytes());
    }
    let mut offset = 12 + 16 * tables.len();
    for (tag, t) in &tables {
        out.extend_from_slice(*tag);
        for v in [checksum(t), offset as u32, t.len() as u32] {
            out.extend_from_slice(&v.to_be_bytes());
        }
        offset += t.len().next_multiple_of(4);
    }
    for (_, t) in &tables {
        out.extend_from_slice(t);
        out.resize(out.len().next_multiple_of(4), 0);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn font(tags: &[(&[u8; 4], &[u8])]) -> Vec<u8> {
        let mut out = vec![0, 1, 0, 0, 0, tags.len() as u8, 0, 0, 0, 0, 0, 0];
        let mut at = 12 + 16 * tags.len();
        for (tag, bytes) in tags {
            out.extend_from_slice(*tag);
            out.extend_from_slice(&checksum(bytes).to_be_bytes());
            out.extend_from_slice(&(at as u32).to_be_bytes());
            out.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
            at += bytes.len().next_multiple_of(4);
        }
        for (_, bytes) in tags {
            out.extend_from_slice(bytes);
            out.resize(out.len().next_multiple_of(4), 0);
        }
        out
    }

    const NEEDED: [(&[u8; 4], &[u8]); 6] = [
        (b"glyf", b"outline"), (b"head", b"h"), (b"hhea", b"hh"),
        (b"hmtx", b"widths"), (b"loca", b"offs"), (b"maxp", b"mx"),
    ];

    #[test]
    fn drops_only_the_names() {
        let mut full = vec![(b"cvt ", &b"values"[..]), (b"fpgm", b"program")];
        full.extend(NEEDED);
        full.push((b"name", b"a long family name"));
        full.push((b"post", b"names"));
        full.push((b"prep", b"setup"));
        let mut kept = full.clone();
        kept.retain(|t| t.0 != b"name");
        let (slimmed, mut want) = (slim(&font(&full)).unwrap(), font(&kept));
        // Search range, entry selector and range shift for ten tables.
        want[6..12].copy_from_slice(&[0, 128, 0, 3, 0, 32]);
        assert_eq!(slimmed, want);
    }

    #[test]
    fn leaves_other_programs_alone() {
        assert!(slim(&font(&NEEDED[1..])).is_none());
        assert!(slim(b"OTTO").is_none());
        assert!(slim(&font(&NEEDED)[..60]).is_none());
    }
}
