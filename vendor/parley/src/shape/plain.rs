//! Place printable ASCII without running the shaper.
//!
//! A face qualifies only if its tables prove that such text keeps its nominal
//! glyphs and that every adjustment depends on two neighbours alone. The pair
//! values are never read from the font here. They are taken from the shaper's
//! own output, so whichever kerning table it prefers is the one replayed.

use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering::Relaxed};

use crate::FontData;
use crate::layout::{Glyph, data::{ClusterData, ClusterInfo}};
use swash::text::cluster::CharInfo;
use harfrust::{GlyphInfo, GlyphPosition};
use skrifa::{
    FontRef, GlyphId, MetadataProvider, Tag,
    raw::{
        TableProvider,
        tables::{
            gpos::{PairPos, PositionSubtables as Pos, SinglePos},
            gsub::{SingleSubst, SubstitutionSubtables as Sub},
            layout::{ChainedSequenceContext as Chain, CoverageTable, ScriptList, SequenceContext as Seq},
        },
    },
};

const FIRST: u8 = b' ';
const COUNT: usize = 95;
/// Not seen in shaped text yet.
const UNKNOWN: u32 = pack(i16::MIN, 0);
/// The pair may form a ligature or is placed in some other way.
const SHAPED: u32 = pack(i16::MIN, 1);

/// What a pair adds to the advance of its first glyph, and to both the offset
/// and the advance of its second. `GPOS` moves the first glyph alone, while a
/// `kern` table shares its value between the two.
const fn pack(own: i16, given: i16) -> u32 {
    (own as u16 as u32) << 16 | given as u16 as u32
}

const fn unpack(pair: u32) -> (i16, i16) {
    ((pair >> 16) as u16 as i16, pair as u16 as i16)
}

/// A face as one thread sees it. Proving it costs about as much as shaping a
/// few thousand characters, so it first has to be in use for that long.
pub(crate) enum Entry {
    Counting(usize),
    Settled(Option<Arc<Face>>),
}

impl Entry {
    pub(super) fn new(font: &FontData, locale: Option<swash::text::Language>) -> Self {
        shared(font, locale, false).map_or(Self::Counting(0), Self::Settled)
    }

    #[inline]
    pub(super) fn face(&mut self, font: &FontData, locale: Option<swash::text::Language>, len: usize) -> Option<&Arc<Face>> {
        if let Self::Counting(seen) = self {
            *seen += len;
            if *seen < 4096 {
                return None;
            }
            *self = Self::Settled(shared(font, locale, true).flatten());
        }
        match self {
            Self::Settled(face) => face.as_ref(),
            Self::Counting(_) => None,
        }
    }
}

/// Proofs and learned pairs hold for as long as a blob keeps its identity,
/// on every thread. None if this face was not inspected yet.
fn shared(font: &FontData, locale: Option<swash::text::Language>, inspect: bool) -> Option<Option<Arc<Face>>> {
    let read = || Face::inspect(font.data.as_ref(), font.index).map(Arc::new);
    #[cfg(feature = "std")]
    {
        type Known = Vec<(u64, u32, Option<swash::text::Language>, Option<Arc<Face>>)>;
        static KNOWN: std::sync::Mutex<Known> = std::sync::Mutex::new(Vec::new());
        let mut known = KNOWN.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let key = (font.data.id(), font.index, locale);
        if let Some(at) = known.iter().position(|e| (e.0, e.1, e.2) == key) {
            // Keep the faces in use at the end.
            known[at..].rotate_left(1);
        } else if inspect {
            if known.len() >= 32 {
                known.remove(0);
            }
            known.push((key.0, key.1, key.2, read()));
        } else {
            return None;
        }
        known.last().map(|e| e.3.clone())
    }
    #[cfg(not(feature = "std"))]
    {
        let _ = locale;
        inspect.then(read)
    }
}

pub(crate) struct Face {
    ids: [u16; COUNT],
    widths: [u16; COUNT],
    /// Characters that no applicable rule can start on.
    usable: u128,
    /// Any thread may fill in a pair. All of them derive the same value.
    pairs: Box<[AtomicU32]>,
}

struct Proof<'a> {
    ids: &'a [u16; COUNT],
    usable: u128,
    ligatures: Vec<(usize, usize)>,
}

impl Proof<'_> {
    fn chars(&self, coverage: &CoverageTable<'_>) -> u128 {
        self.matching(|id| coverage.get(id).is_some())
    }

    fn matching(&self, f: impl Fn(GlyphId) -> bool) -> u128 {
        self.ids.iter().enumerate()
            .filter(|(_, id)| **id != 0 && f(GlyphId::new(u32::from(**id))))
            .fold(0, |set, (i, _)| set | 1 << (i + FIRST as usize))
    }

    fn exclude(&mut self, coverage: CoverageTable<'_>) {
        self.usable &= !self.chars(&coverage);
    }

    fn chain(&mut self, chain: Chain<'_>) -> Option<()> {
        match chain {
            Chain::Format1(v) => self.exclude(v.coverage().ok()?),
            Chain::Format2(v) => self.exclude(v.coverage().ok()?),
            Chain::Format3(v) => {
                // One position that no printable ASCII character can fill
                // is enough. Most such rules wait for a combining mark.
                for list in [v.backtrack_coverages(), v.input_coverages(), v.lookahead_coverages()] {
                    for c in list.iter() {
                        if self.chars(&c.ok()?) == 0 {
                            return Some(());
                        }
                    }
                }
                self.exclude(v.input_coverages().get(0).ok()?);
            }
        }
        Some(())
    }

    fn sequence(&mut self, sequence: Seq<'_>) -> Option<()> {
        self.exclude(match sequence {
            Seq::Format1(v) => v.coverage(),
            Seq::Format2(v) => v.coverage(),
            Seq::Format3(v) => v.coverages().get(0),
        }.ok()?);
        Some(())
    }

    fn substitutions(&mut self, face: &FontRef<'_>) -> Option<()> {
        let table = face.gsub().ok()?;
        if table.feature_variations().is_some() || required(table.script_list().ok()?)? {
            return None;
        }
        let (features, lookups) = (table.feature_list().ok()?, table.lookup_list().ok()?);
        for record in features.feature_records() {
            if optional(record.feature_tag()) {
                continue;
            }
            for i in record.feature(features.offset_data()).ok()?.lookup_list_indices() {
                let lookup = lookups.lookups().get(i.get() as usize).ok()?;
                let skips = lookup.lookup_flag().to_bits() & SKIPS != 0;
                match lookup.subtables().ok()? {
                    Sub::Single(t) => for s in t.iter() {
                        self.exclude(match s.ok()? {
                            SingleSubst::Format1(v) => v.coverage(),
                            SingleSubst::Format2(v) => v.coverage(),
                        }.ok()?);
                    },
                    Sub::Multiple(t) => for s in t.iter() { self.exclude(s.ok()?.coverage().ok()?); },
                    Sub::Alternate(t) => for s in t.iter() { self.exclude(s.ok()?.coverage().ok()?); },
                    Sub::Reverse(t) => for s in t.iter() { self.exclude(s.ok()?.coverage().ok()?); },
                    Sub::Contextual(t) => for s in t.iter() { self.sequence(s.ok()?)?; },
                    Sub::ChainContextual(t) => for s in t.iter() { self.chain(s.ok()?)?; },
                    Sub::Ligature(t) => for s in t.iter() {
                        let s = s.ok()?;
                        let coverage = s.coverage().ok()?;
                        if skips {
                            self.exclude(coverage);
                            continue;
                        }
                        for left in 0..COUNT {
                            let id = GlyphId::new(u32::from(self.ids[left]));
                            let Some(set) = coverage.get(id).filter(|_| self.ids[left] != 0) else { continue };
                            for ligature in s.ligature_sets().get(set as usize).ok()?.ligatures().iter() {
                                let ligature = ligature.ok()?;
                                let rest = ligature.component_glyph_ids();
                                let Some(next) = rest.first() else {
                                    self.usable &= !(1 << (left + FIRST as usize));
                                    continue;
                                };
                                if rest.iter().any(|c| !self.ids.contains(&c.get().to_u16())) {
                                    continue;
                                }
                                let next = next.get().to_u16();
                                for right in (0..COUNT).filter(|&r| self.ids[r] == next) {
                                    self.ligatures.push((left, right));
                                }
                            }
                        }
                    },
                }
            }
        }
        Some(())
    }

    fn positions(&mut self, face: &FontRef<'_>) -> Option<()> {
        let table = face.gpos().ok()?;
        if table.feature_variations().is_some() || required(table.script_list().ok()?)? {
            return None;
        }
        let (features, lookups) = (table.feature_list().ok()?, table.lookup_list().ok()?);
        for record in features.feature_records() {
            if optional(record.feature_tag()) {
                continue;
            }
            for i in record.feature(features.offset_data()).ok()?.lookup_list_indices() {
                let lookup = lookups.lookups().get(i.get() as usize).ok()?;
                let skips = lookup.lookup_flag().to_bits() & SKIPS != 0;
                match lookup.subtables().ok()? {
                    Pos::Pair(t) => for s in t.iter() {
                        let (first, second) = match s.ok()? {
                            PairPos::Format1(v) => (v.value_format1(), v.value_format2()),
                            PairPos::Format2(v) => (v.value_format1(), v.value_format2()),
                        };
                        // A value for the second glyph makes the shaper step
                        // over it, so the next pair would depend on this one.
                        if skips || first.bits() & !X_ADVANCE != 0 || second.bits() != 0 {
                            return None;
                        }
                    },
                    Pos::Single(t) => for s in t.iter() {
                        self.exclude(match s.ok()? {
                            SinglePos::Format1(v) => v.coverage(),
                            SinglePos::Format2(v) => v.coverage(),
                        }.ok()?);
                    },
                    Pos::Cursive(t) => for s in t.iter() { self.exclude(s.ok()?.coverage().ok()?); },
                    Pos::MarkToBase(t) => for s in t.iter() { self.exclude(s.ok()?.mark_coverage().ok()?); },
                    Pos::MarkToLig(t) => for s in t.iter() { self.exclude(s.ok()?.mark_coverage().ok()?); },
                    Pos::MarkToMark(t) => for s in t.iter() { self.exclude(s.ok()?.mark1_coverage().ok()?); },
                    Pos::Contextual(t) => for s in t.iter() { self.sequence(s.ok()?)?; },
                    Pos::ChainContextual(t) => for s in t.iter() { self.chain(s.ok()?)?; },
                }
            }
        }
        Some(())
    }
}

const X_ADVANCE: u16 = 4;
/// Lookup flags that step over base glyphs or ligatures.
const SKIPS: u16 = 2 | 4;

fn required(scripts: ScriptList<'_>) -> Option<bool> {
    for record in scripts.script_records() {
        let script = record.script(scripts.offset_data()).ok()?;
        if let Some(lang) = script.default_lang_sys() {
            if lang.ok()?.required_feature_index() != 0xffff {
                return Some(true);
            }
        }
        for record in script.lang_sys_records() {
            if record.lang_sys(script.offset_data()).ok()?.required_feature_index() != 0xffff {
                return Some(true);
            }
        }
    }
    Some(false)
}

/// Features that only apply when a style asks for them. The caller does not
/// use this path for such a style. Any unlisted tag counts as applied.
fn optional(tag: Tag) -> bool {
    let tag = tag.to_be_bytes();
    matches!(&tag, b"aalt" | b"salt" | b"ordn" | b"frac" | b"numr" | b"dnom" | b"sups" | b"subs"
        | b"sinf" | b"zero" | b"onum" | b"lnum" | b"pnum" | b"tnum" | b"dlig" | b"hlig" | b"hist"
        | b"case" | b"smcp" | b"c2sc" | b"pcap" | b"c2pc" | b"unic" | b"titl" | b"swsh" | b"cswh"
        | b"cpsp" | b"vert" | b"vrt2" | b"vkrn" | b"palt" | b"halt" | b"vpal" | b"vhal" | b"valt")
        || (tag.starts_with(b"ss") || tag.starts_with(b"cv")) && tag[2..].iter().all(u8::is_ascii_digit)
}

impl Face {
    pub(super) fn inspect(bytes: &[u8], index: u32) -> Option<Self> {
        let face = FontRef::from_index(bytes, index).ok()?;
        let has = |name| face.table_data(Tag::new(name)).is_some();
        if [b"morx", b"mort", b"kerx", b"trak", b"fvar"].into_iter().any(has) {
            return None;
        }
        let (map, metrics) = (face.charmap(), face.hmtx().ok()?);
        let (mut ids, mut widths) = ([0; COUNT], [0; COUNT]);
        for (i, (id, width)) in ids.iter_mut().zip(&mut widths).enumerate() {
            let glyph = map.map(FIRST + i as u8).unwrap_or_default();
            *id = u16::try_from(glyph.to_u32()).ok()?;
            *width = metrics.advance(glyph)?;
        }
        let mut proof = Proof { ids: &ids, usable: 0, ligatures: Vec::new() };
        proof.usable = proof.matching(|_| true);
        if let Some(Ok(classes)) = face.gdef().ok().and_then(|t| t.glyph_class_def()) {
            let marks = proof.matching(|id| classes.get(id) == 3);
            proof.usable &= !marks;
        }
        if has(b"GSUB") {
            proof.substitutions(&face)?;
        }
        if has(b"GPOS") {
            proof.positions(&face)?;
        }
        if has(b"kern") {
            for table in face.kern().ok()?.subtables() {
                let table = table.ok()?;
                if !table.is_vertical()
                    && (table.is_state_machine() || table.is_cross_stream() || table.is_variable())
                {
                    return None;
                }
            }
        }
        let Proof { usable, ligatures, .. } = proof;
        let pairs: Box<[_]> = (0..COUNT * COUNT).map(|_| AtomicU32::new(UNKNOWN)).collect();
        for (left, right) in ligatures {
            pairs[left * COUNT + right].store(SHAPED, Relaxed);
        }
        Some(Self { ids, widths, usable, pairs })
    }

    #[inline]
    pub(super) fn covers(&self, used: u128) -> bool {
        used & !self.usable == 0
    }

    /// Fill in the shaped glyphs of `text`, which must be covered. False if
    /// it holds a pair that only the shaper can place.
    pub(crate) fn place(&self, text: &[u8], infos: &mut Vec<GlyphInfo>, positions: &mut Vec<GlyphPosition>) -> bool {
        infos.clear();
        positions.clear();
        infos.reserve(text.len());
        positions.reserve(text.len());
        let mut given = 0;
        for (i, &b) in text.iter().enumerate() {
            let slot = usize::from(b - FIRST);
            let (own, next) = match text.get(i + 1) {
                Some(&next) => unpack(self.pairs[slot * COUNT + usize::from(next - FIRST)].load(Relaxed)),
                None => (0, 0),
            };
            if own == i16::MIN {
                return false;
            }
            let mut info = GlyphInfo::default();
            info.glyph_id = u32::from(self.ids[slot]);
            info.cluster = i as u32;
            infos.push(info);
            let mut position = GlyphPosition::default();
            position.x_advance = i32::from(self.widths[slot]) + given + i32::from(own);
            position.x_offset = given;
            positions.push(position);
            given = i32::from(next);
        }
        true
    }

    /// Append one cluster per character of `text`, as `process_clusters` would
    /// after `place`, and return its run advance. Nothing is appended if the
    /// text holds a pair that only the shaper can place.
    pub(crate) fn lay(
        &self, text: &[u8], chars: &[(CharInfo, u16)], scale: f32,
        clusters: &mut Vec<ClusterData>, glyphs: &mut Vec<Glyph>,
    ) -> Option<f32> {
        let (first_cluster, first_glyph) = (clusters.len(), glyphs.len());
        let mut given = 0;
        let mut unknown = false;
        let mut run_advance = 0.;
        let mut last = 0.;
        clusters.extend(text.iter().zip(chars).enumerate().map(|(i, (&b, &(info, style_index)))| {
            let slot = usize::from(b - FIRST);
            let (own, next) = match text.get(i + 1) {
                Some(&next) => unpack(self.pairs[slot * COUNT + usize::from(next - FIRST)].load(Relaxed)),
                None => (0, 0),
            };
            unknown |= own == i16::MIN;
            let id = u32::from(self.ids[slot]);
            let advance = (i32::from(self.widths[slot]) + given + i32::from(own)) as f32 * scale;
            let x = given as f32 * scale;
            // The total leaves out the final cluster.
            run_advance += last;
            last = advance;
            given = i32::from(next);
            let (glyph_len, glyph_offset) = if x == 0. {
                (0xFF, id)
            } else {
                glyphs.push(Glyph { id, style_index, x, y: 0., advance });
                (1, (glyphs.len() - 1 - first_glyph) as u32)
            };
            ClusterData {
                info: ClusterInfo::new(info.boundary(), b as char),
                flags: 0,
                style_index,
                glyph_len,
                text_len: 1,
                glyph_offset,
                text_offset: i as u16,
                advance,
            }
        }));
        if unknown {
            clusters.truncate(first_cluster);
            glyphs.truncate(first_glyph);
            return None;
        }
        Some(run_advance)
    }

    /// Remember the pairs of a covered text that the shaper has placed.
    pub(super) fn learn(&self, text: &[u8], infos: &[GlyphInfo], positions: &[GlyphPosition]) {
        for (g, p) in infos.windows(2).zip(positions.windows(2)) {
            let at = g[0].cluster as usize;
            if g[1].cluster as usize != at + 1 {
                continue;
            }
            let (left, right) = (usize::from(text[at] - FIRST), usize::from(text[at + 1] - FIRST));
            let known = &self.pairs[left * COUNT + right];
            if known.load(Relaxed) != UNKNOWN {
                continue;
            }
            let nominal = g[0].glyph_id == u32::from(self.ids[left])
                && g[1].glyph_id == u32::from(self.ids[right])
                && p.iter().all(|p| p.y_offset == 0 && p.y_advance == 0);
            // What the previous pair gave the left glyph is its offset.
            let own = p[0].x_advance - i32::from(self.widths[left]) - p[0].x_offset;
            let pair = match (i16::try_from(own), i16::try_from(p[1].x_offset)) {
                (Ok(own), Ok(given)) if nominal && own != i16::MIN => pack(own, given),
                _ => SHAPED,
            };
            known.store(pair, Relaxed);
        }
    }
}

#[cfg(test)]
impl Face {
    /// A made up face in which some pairs are kerned and a few unknown.
    pub(crate) fn sample(mut next: impl FnMut(usize) -> usize) -> Self {
        let mut pair = |_| AtomicU32::new(match next(40) {
            0 => UNKNOWN,
            1 => SHAPED,
            2..=5 => pack(-(next(200) as i16), 0),
            6..=9 => { let v = -(next(100) as i16); pack(v, v) }
            _ => pack(0, 0),
        });
        let pairs = (0..COUNT * COUNT).map(&mut pair).collect();
        Self {
            ids: core::array::from_fn(|i| 3 + i as u16),
            widths: core::array::from_fn(|i| 400 + 37 * (i as u16 % 19)),
            usable: u128::MAX,
            pairs,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_face() -> Face {
        Face::inspect(include_bytes!("../../../../tests/support/pairs.ttf"), 0).unwrap()
    }

    #[test]
    fn ligature_cannot_be_overwritten_by_nominal_pair_learning() {
        let face = test_face();
        let (mut infos, mut positions) = (Vec::new(), Vec::new());
        for (i, b) in b"fi".iter().enumerate() {
            let mut info = GlyphInfo::default();
            info.glyph_id = u32::from(face.ids[(b - FIRST) as usize]);
            info.cluster = i as u32;
            infos.push(info);
            let mut pos = GlyphPosition::default();
            pos.x_advance = 600;
            positions.push(pos);
        }
        face.learn(b"fi", &infos, &positions);
        assert!(!face.place(b"fi", &mut infos, &mut positions));
    }

    #[test]
    fn repeated_digits_replay_the_shaped_adjustment() {
        let face = test_face();
        let (mut infos, mut positions) = (Vec::new(), Vec::new());
        assert!(!face.place(b"11", &mut infos, &mut positions));
        // The fixture's GPOS table takes 140 units off the first 1.
        for (cluster, advance) in [460, 600].into_iter().enumerate() {
            let mut info = GlyphInfo::default();
            info.glyph_id = u32::from(face.ids[(b'1' - FIRST) as usize]);
            info.cluster = cluster as u32;
            infos.push(info);
            let mut pos = GlyphPosition::default();
            pos.x_advance = advance;
            positions.push(pos);
        }
        face.learn(b"11", &infos, &positions);
        assert!(face.place(b"111", &mut infos, &mut positions));
        assert_eq!(positions.iter().map(|p| p.x_advance).collect::<Vec<_>>(), [460, 460, 600]);
        assert!(positions.iter().all(|p| p.x_offset == 0));
    }
}
