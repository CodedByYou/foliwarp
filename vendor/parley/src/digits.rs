//! Reuse an already shaped line when only interchangeable ASCII digits change.
//! Never infer tabular figures from the font family or from equal string lengths.
use alloc::sync::Arc;

use crate::layout::Storage;
use crate::{FontData, Layout, style::Brush};
use skrifa::{
    FontRef, MetadataProvider, Tag,
    raw::{
        TableProvider,
        tables::{
            gpos::{PairPos, PositionSubtables as Pos, SinglePos, ValueRecord},
            gsub::{SingleSubst, SubstitutionSubtables as Sub},
            kern::SubtableKind as Kern,
            layout::{ChainedSequenceContext as Chain, CoverageTable},
        },
    },
};

struct Alphabet {
    // Zero excludes a character from replay. This is deliberately a small
    // alphabet: printable ASCII is insensitive to Unicode digit joining.
    ids: [u16; 160],
    // A lookup can start here but cannot see a changing figure.
    // Keep its nominal ID for pair analysis and for already shaped,
    // unchanged characters only. Never synthesize one from the cmap.
    fixed_only: [bool; 160],
    // Bit d of `after[x]` says that the pair (x, d) can be adjusted, and of
    // `before[x]` that (d, x) can. Kerning tables usually hold very few
    // figure pairs, such as "11". Only text containing one is not replayable.
    after: [u16; 160],
    before: [u16; 160],
    kerned: bool,
    // An excluded character is still inert as a neighbour unless one of its
    // lookups can also see a figure.
    reaches: [bool; 160],
}

impl Alphabet {
    /// No figure takes part in an adjusted pair. Pairs without a figure
    /// are the same in every value that shares the numeric pattern.
    fn steady(&self, text: &str) -> bool {
        if !self.kerned {
            return true;
        }
        let mut last = None;
        for ch in text.chars() {
            let Some(slot) = slot(ch) else { return false };
            if let Some(left) = last {
                if (48..58).contains(&slot) && self.after[left] & (1u16 << (slot - 48)) != 0
                    || (48..58).contains(&left) && self.before[slot] & (1u16 << (left - 48)) != 0
                {
                    return false;
                }
            }
            last = Some(slot);
        }
        true
    }

    /// Byte positions of the figures whose place depends on a neighbour, for
    /// a text of at most 64 bytes. All others may take any figure that does
    /// not form such a pair either.
    fn held(&self, text: &str) -> Option<u64> {
        if !self.kerned {
            return Some(0);
        }
        let mut held = 0;
        let mut last: Option<(usize, usize)> = None;
        for (at, ch) in text.char_indices() {
            let slot = slot(ch)?;
            if at >= 64 {
                return None;
            }
            if let Some((left, before)) = last {
                let (a, b) = ((48..58).contains(&left), (48..58).contains(&slot));
                if b && self.after[left] & (1u16 << (slot - 48)) != 0
                    || a && self.before[slot] & (1u16 << (left - 48)) != 0
                {
                    held |= u64::from(a) << before | u64::from(b) << at;
                }
            }
            last = Some((slot, at));
        }
        Some(held)
    }

    fn pair(&mut self, left: usize, right: usize) {
        if (48..58).contains(&right) {
            self.after[left] |= 1 << (right - 48);
            self.kerned = true;
        }
        if (48..58).contains(&left) {
            self.before[right] |= 1 << (left - 48);
            self.kerned = true;
        }
    }

    // Record the union of all adjusted pairs, whichever table the shaper uses.
    fn pairs(&mut self, table: &PairPos<'_>) -> Option<()> {
        let moves = |v: &ValueRecord| {
            [v.x_placement(), v.y_placement(), v.x_advance(), v.y_advance()]
                .iter()
                .any(|n| n.is_some_and(|n| n != 0))
                || [v.x_placement_device, v.y_placement_device, v.x_advance_device, v.y_advance_device]
                    .iter()
                    .any(|o| !o.get().is_null())
        };
        let gid = |id: u16| skrifa::GlyphId::new(u32::from(id));
        let ids = self.ids;
        match table {
            PairPos::Format1(t) => {
                let coverage = t.coverage().ok()?;
                for (left, &id) in ids.iter().enumerate().filter(|(_, id)| **id != 0) {
                    let Some(i) = coverage.get(gid(id)) else { continue };
                    for record in t.pair_sets().get(i as usize).ok()?.pair_value_records().iter() {
                        let record = record.ok()?;
                        if !moves(record.value_record1()) && !moves(record.value_record2()) {
                            continue;
                        }
                        let second = record.second_glyph().to_u16();
                        for (right, _) in ids.iter().enumerate().filter(|(_, id)| **id == second) {
                            self.pair(left, right);
                        }
                    }
                }
            }
            PairPos::Format2(t) => {
                let (coverage, first, second) =
                    (t.coverage().ok()?, t.class_def1().ok()?, t.class_def2().ok()?);
                let records = t.class1_records();
                for (left, &a) in ids.iter().enumerate().filter(|(_, id)| **id != 0) {
                    if coverage.get(gid(a)).is_none() {
                        continue;
                    }
                    let row = records.get(first.get(gid(a)) as usize).ok()?;
                    for (right, &b) in ids.iter().enumerate().filter(|(_, id)| **id != 0) {
                        if !(48..58).contains(&left) && !(48..58).contains(&right) {
                            continue;
                        }
                        let v = row.class2_records().get(second.get(gid(b)) as usize).ok()?;
                        if moves(v.value_record1()) || moves(v.value_record2()) {
                            self.pair(left, right);
                        }
                    }
                }
            }
        }
        Some(())
    }

    fn fixed_lookup(&mut self, coverage: CoverageTable<'_>) {
        for (i, id) in self.ids.iter_mut().enumerate() {
            if *id == 0 || coverage.get(skrifa::GlyphId::new(*id as u32)).is_none() {
                continue;
            }
            if (48..58).contains(&i) {
                *id = 0;
            } else {
                self.fixed_only[i] = true;
            }
        }
    }

    fn exclude(&mut self, coverage: CoverageTable<'_>, figures: bool) {
        for (gid, reaches) in self.ids.iter_mut().zip(&mut self.reaches) {
            if *gid != 0 && coverage.get(skrifa::GlyphId::new(*gid as u32)).is_some() {
                *gid = 0;
                *reaches |= figures;
            }
        }
    }

    // Every column of a table asks about the same few faces. A blob's
    // identity is never reused, so the answer holds for its lifetime.
    fn inspect(data: &FontData) -> Option<Arc<Self>> {
        let read = || Some(Arc::new(Self::from_face(FontRef::from_index(data.data.as_ref(), data.index).ok()?)?));
        #[cfg(feature = "std")]
        {
            std::thread_local! {
                static KNOWN: core::cell::RefCell<alloc::vec::Vec<(u64, u32, Option<Arc<Alphabet>>)>> =
                    const { core::cell::RefCell::new(alloc::vec::Vec::new()) };
            }
            let key = (data.data.id(), data.index);
            KNOWN.with_borrow_mut(|known| {
                if let Some(entry) = known.iter().find(|e| (e.0, e.1) == key) {
                    return entry.2.clone();
                }
                if known.len() >= 8 {
                    known.remove(0);
                }
                known.push((key.0, key.1, read()));
                known.last()?.2.clone()
            })
        }
        #[cfg(not(feature = "std"))]
        read()
    }

    fn from_face(face: FontRef<'_>) -> Option<Self> {
        let has = |name| face.table_data(Tag::new(name)).is_some();
        if [b"morx", b"mort", b"kerx", b"trak", b"fvar"]
            .into_iter()
            .any(has)
        {
            return None;
        }
        let map = face.charmap();
        let mut safe = Self { fixed_only: [false; 160], ids: [0; 160], after: [0; 160], before: [0; 160], kerned: false, reaches: [false; 160] };
        for ch in 32..127u8 {
            safe.ids[ch as usize] = u16::try_from(map.map(ch).unwrap_or_default().to_u32()).ok()?;
        }
        // Keep currency symbols fixed in a numeric pattern. Check their
        // coverage too, since a lookup starting on a prefix may reach a digit.
        for (slot, ch) in safe.ids[128..].iter_mut().zip(CURRENCY.chars()) {
            *slot = u16::try_from(map.map(ch).unwrap_or_default().to_u32()).ok()?;
        }
        for (reaches, id) in safe.reaches.iter_mut().zip(&safe.ids) {
            *reaches = *id == 0;
        }
        let figures: [u16; 10] = core::array::from_fn(|d| safe.ids[48 + d]);
        let figure = |c: CoverageTable<'_>| figures.iter().any(|&id| c.get(skrifa::GlyphId::new(u32::from(id))).is_some());
        // Ignore only explicitly opt-in features. Reject required features,
        // custom feature sets, unsupported tables and unknown lookup formats.
        // No lookup can start on the remaining alphabet, so its contextual
        // rules cannot reach a changed digit from an unchanged neighbour.
        if has(b"GSUB") {
            let sub = face.gsub().ok()?;
            if sub.feature_variations().is_some() {
                return None;
            }
            let scripts = sub.script_list().ok()?;
            for rec in scripts.script_records() {
                let script = rec.script(scripts.offset_data()).ok()?;
                if let Some(lang) = script.default_lang_sys() {
                    if lang.ok()?.required_feature_index() != 0xffff {
                        return None;
                    }
                }
                for rec in script.lang_sys_records() {
                    if rec
                        .lang_sys(script.offset_data())
                        .ok()?
                        .required_feature_index()
                        != 0xffff
                    {
                        return None;
                    }
                }
            }
            let list = sub.lookup_list().ok()?;
            let features = sub.feature_list().ok()?;
            for record in features.feature_records() {
                let tag = record.feature_tag().to_be_bytes();
                if matches!(
                    &tag,
                    b"aalt"
                        | b"salt"
                        | b"ordn"
                        | b"frac"
                        | b"numr"
                        | b"dnom"
                        | b"sups"
                        | b"subs"
                        | b"sinf"
                        | b"zero"
                        | b"onum"
                        | b"lnum"
                        | b"pnum"
                        | b"tnum"
                ) || (tag.starts_with(b"ss") && tag[2..].iter().all(u8::is_ascii_digit))
                {
                    continue;
                }
                for i in record
                    .feature(features.offset_data())
                    .ok()?
                    .lookup_list_indices()
                {
                    let lookup = list.lookups().get(i.get() as usize).ok()?;
                    match lookup.subtables().ok()? {
                        Sub::Single(t) => {
                            for s in t.iter() {
                                safe.fixed_lookup(
                                    match s.ok()? {
                                        SingleSubst::Format1(v) => v.coverage(),
                                        SingleSubst::Format2(v) => v.coverage(),
                                    }
                                    .ok()?,
                                );
                            }
                        }
                        Sub::Ligature(t) => {
                            for s in t.iter() {
                                let s = s.ok()?;
                                let mut seen = false;
                                for set in s.ligature_sets().iter() {
                                    for lig in set.ok()?.ligatures().iter() {
                                        seen |= lig.ok()?.component_glyph_ids().iter()
                                            .any(|id| figures.contains(&id.get().to_u16()));
                                    }
                                }
                                safe.exclude(s.coverage().ok()?, seen);
                            }
                        }
                        Sub::ChainContextual(t) => {
                            for s in t.iter() {
                                let s = s.ok()?;
                                let seen = sees(&s, &figure)?;
                                let coverage = match s {
                                    Chain::Format1(v) => v.coverage(),
                                    Chain::Format2(v) => v.coverage(),
                                    Chain::Format3(v) => v.input_coverages().get(0),
                                }.ok()?;
                                if seen {
                                    safe.exclude(coverage, true);
                                } else {
                                    safe.fixed_lookup(coverage);
                                }
                            }
                        }
                        _ => return None,
                    }
                }
            }
        }
        if has(b"GPOS") {
            let pos = face.gpos().ok()?;
            if pos.feature_variations().is_some() {
                return None;
            }
            for lookup in pos.lookup_list().ok()?.lookups().iter() {
                match lookup.ok()?.subtables().ok()? {
                    Pos::Single(t) => {
                        for s in t.iter() {
                            safe.fixed_lookup(
                                match s.ok()? {
                                    SinglePos::Format1(v) => v.coverage(),
                                    SinglePos::Format2(v) => v.coverage(),
                                }
                                .ok()?,
                            );
                        }
                    }
                    Pos::Pair(t) => {
                        for s in t.iter() {
                            safe.pairs(&s.ok()?)?;
                        }
                    }
                    Pos::MarkToMark(t) => {
                        for s in t.iter() {
                            safe.exclude(s.ok()?.mark1_coverage().ok()?, true);
                        }
                    }
                    Pos::MarkToLig(t) => {
                        for s in t.iter() {
                            safe.exclude(s.ok()?.mark_coverage().ok()?, true);
                        }
                    }
                    Pos::ChainContextual(t) => {
                        for s in t.iter() {
                            let s = s.ok()?;
                            let seen = sees(&s, &figure)?;
                            safe.exclude(
                                match s {
                                    Chain::Format1(v) => v.coverage(),
                                    Chain::Format2(v) => v.coverage(),
                                    Chain::Format3(v) => v.input_coverages().get(0),
                                }
                                .ok()?,
                                seen,
                            );
                        }
                    }
                    Pos::MarkToBase(t) => {
                        for s in t.iter() {
                            safe.exclude(s.ok()?.mark_coverage().ok()?, true);
                        }
                    }
                    _ => return None,
                }
            }
        }
        if has(b"kern") {
            for table in face.kern().ok()?.subtables() {
                let table = table.ok()?;
                if table.is_vertical() {
                    continue;
                }
                if table.is_state_machine() || table.is_cross_stream() || table.is_variable() {
                    return None;
                }
                let kind = table.kind().ok()?;
                let gid = |i: usize| skrifa::GlyphId::new(u32::from(safe.ids[i]));
                let kerned = |a: usize, b: usize| {
                    let (a, b) = (gid(a), gid(b));
                    match &kind {
                        Kern::Format0(t) => t.kerning(a, b),
                        Kern::Format2(t) => t.kerning(a, b),
                        Kern::Format3(t) => t.kerning(a, b),
                        Kern::Format1(_) => Some(1),
                    }
                    .is_some_and(|v| v != 0)
                };
                let mut found = [(0u16, 0u16); 160];
                for x in (0..160).filter(|&x| safe.ids[x] != 0) {
                    for d in 0..10 {
                        found[x].0 |= u16::from(kerned(x, 48 + d)) << d;
                        found[x].1 |= u16::from(kerned(48 + d, x)) << d;
                    }
                }
                for (x, (after, before)) in found.into_iter().enumerate() {
                    safe.after[x] |= after;
                    safe.before[x] |= before;
                    safe.kerned |= after | before != 0;
                }
            }
        }
        safe.ids[48..58].iter().all(|id| *id != 0).then_some(safe)
    }
}

// Whether the context of a chained lookup can include a figure.
fn sees(chain: &Chain<'_>, figure: &impl Fn(CoverageTable<'_>) -> bool) -> Option<bool> {
    let Chain::Format3(v) = chain else { return Some(true) };
    for list in [v.backtrack_coverages(), v.input_coverages(), v.lookahead_coverages()] {
        for c in list.iter() {
            if figure(c.ok()?) {
                return Some(true);
            }
        }
    }
    Some(false)
}

/// Substitutions proven by actual shaping for one face, style and scale.
pub struct Digits {
    face: FontData,
    alphabet: Arc<Alphabet>,
    observed: [Option<f32>; 10],
}

impl Digits {
    pub(crate) fn new(face: &FontData) -> Option<Self> {
        Some(Self {
            face: face.clone(),
            alphabet: Alphabet::inspect(face)?,
            observed: [None; 10],
        })
    }

    /// Construct from an unbroken plain leaf. The caller keeps the shaping
    /// style and font selection context fixed until this object is dropped.
    pub fn from_leaf<B: Brush>(layout: &Layout<B>) -> Option<Self> {
        let [font] = layout.data.fonts.as_slice() else { return None };
        Self::new(font)
    }

    /// Reuse clusters before line breaking. No line widths, positions or
    /// brush IDs from the source cell may be reused in the target cell.
    pub fn substitute_leaf<B: Brush>(
        &mut self, old: &str, new: &str, layout: &mut Layout<B>,
    ) -> bool {
        if !layout.data.lines.is_empty() || !layout.data.inline_boxes.is_empty()
            || layout.data.styles.len() != 1 || !layout.data.rtl_edges.is_empty()
            || layout.data.shifted_spans || layout.data.baseline_strut.is_some() {
            return false;
        }
        self.substitute(old, new, layout)
    }

    pub(crate) fn replay<B: Brush>(
        &mut self, old: &str, new: &str, layout: &mut Layout<B>,
    ) -> bool {
        layout.data.lines.len() == 1 && self.substitute(old, new, layout)
    }

    fn substitute<B: Brush>(
        &mut self,
        old: &str,
        new: &str,
        layout: &mut Layout<B>,
    ) -> bool {
        let Storage::Private(data) = &mut layout.data else {
            return false;
        };
        let [font] = data.fonts.as_slice() else {
            return false;
        };
        if font.data.id() != self.face.data.id()
            || font.index != self.face.index
            || data.base_level != 0
            || data.runs.len() != 1
            || old.len() != new.len()
            || data.clusters.len() != old.len()
            || !old.is_ascii()
            || !new.is_ascii()
            || !self.alphabet.steady(old)
            || !self.alphabet.steady(new)
        {
            return false;
        }
        for ((a, b), c) in old.bytes().zip(new.bytes()).zip(&data.clusters) {
            let id = self.alphabet.ids[a as usize];
            if id == 0 || self.alphabet.fixed_only[a as usize]
                || c.glyph_len != 0xff
                || c.glyph_offset != u32::from(id)
                || c.text_len != 1
                || (a != b && !(a.is_ascii_digit() && b.is_ascii_digit()))
            {
                return false;
            }
        }
        // Only use glyphs already seen through the real fallback and shaping
        // path for this style, same face and identical final advance.
        for (ch, c) in old.bytes().zip(&data.clusters) {
            if ch.is_ascii_digit() {
                self.observed[(ch - b'0') as usize] = Some(c.advance);
            }
        }
        for (ch, c) in new.bytes().zip(&data.clusters) {
            if ch.is_ascii_digit() && self.observed[(ch - b'0') as usize] != Some(c.advance) {
                return false;
            }
        }
        for (ch, c) in new.bytes().zip(&mut data.clusters) {
            c.glyph_offset = u32::from(self.alphabet.ids[ch as usize]);
        }
        true
    }
}

fn slot(ch: char) -> Option<usize> {
    if ch.is_ascii() {
        Some(ch as usize)
    } else {
        Some(128 + CURRENCY.chars().position(|c| c == ch)?)
    }
}

const CURRENCY: &str = "¢£¤¥€₹₽₩₺₴₨₱฿₫₪₦₡₲₵₸₮₭₼₾₿";

/// Static face with tabular decimal advances and no applicable default
/// contextual lookups. Callers must also verify the actual shaped glyphs
/// and fallback selection within the same immutable style.
#[derive(Clone)]
pub struct TabularAlphabet(Arc<Alphabet>);

impl TabularAlphabet {
    /// Exclude variable, proportional and substitution-dependent figures.
    pub fn inspect(bytes: &[u8], index: u32) -> Option<Self> {
        let face = FontRef::from_index(bytes, index).ok()?;
        Self::checked(Arc::new(Alphabet::from_face(face.clone())?), &face)
    }

    /// The same proof for a resolved face, kept while its blob is in use.
    pub fn of(font: &FontData) -> Option<Self> {
        let face = FontRef::from_index(font.data.as_ref(), font.index).ok()?;
        Self::checked(Alphabet::inspect(font)?, &face)
    }

    fn checked(alphabet: Arc<Alphabet>, face: &FontRef<'_>) -> Option<Self> {
        let widths = face.hmtx().ok()?;
        let width = |id: u16| widths.advance(skrifa::GlyphId::new(id as u32));
        let first = width(alphabet.ids[48])?;
        alphabet.ids[49..58]
            .iter()
            .all(|&id| width(id) == Some(first))
            .then_some(Self(alphabet))
    }

    /// No figure of `text` belongs to a pair that the face adjusts.
    #[inline]
    pub fn steady(&self, text: &str) -> bool {
        self.0.steady(text)
    }

    /// The figures of `text` that an adjusted pair ties to their value, by
    /// byte position. None outside the proven alphabet or past 64 bytes.
    #[inline]
    pub fn held(&self, text: &str) -> Option<u64> {
        self.0.held(text)
    }

    /// No lookup that starts on this character can see a figure, whether or
    /// not the character keeps its own nominal glyph.
    pub fn inert(&self, ch: char) -> bool {
        slot(ch).is_some_and(|i| !self.0.reaches[i])
    }

    /// Validate an existing shaped glyph for reuse in a template where
    /// all non-digits are byte-identical. The caller must check clusters,
    /// font identity, and the held digit mask of both strings.
    pub fn matches_template(&self, ch: char, glyph: u32) -> bool {
        slot(ch).is_some_and(|i| glyph != 0 && u32::from(self.0.ids[i]) == glyph)
    }

    /// Return a nominal glyph only for a proven independent character.
    pub fn glyph(&self, ch: char) -> Option<u32> {
        let i = slot(ch)?;
        if self.0.fixed_only[i] { return None; }
        let id = self.0.ids[i];
        (id != 0).then_some(u32::from(id))
    }
}

#[cfg(test)]
#[test]
fn fixed_labels_accept_only_the_shaped_glyph_and_guard_digit_context() {
    let bytes = include_bytes!("../../../tests/support/templates.ttf");
    let abc = TabularAlphabet::inspect(bytes, 0).unwrap();
    for ch in ['O', 'r', ' '] {
        let glyph = ch as u32 - 31;
        assert!(abc.matches_template(ch, glyph));
        assert!(!abc.matches_template(ch, glyph + 1));
        assert_eq!(abc.glyph(ch), None);
    }
    assert!(!abc.matches_template('X', 'X' as u32 - 31));
    assert_eq!(abc.held("Order 11"), Some(0b1100_0000));
}
