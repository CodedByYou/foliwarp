use pdf_writer::types::{CidFontType, FontFlags, SystemInfo, UnicodeCmap};
use pdf_writer::writers::WMode;
use pdf_writer::{Chunk, Finish, Name, Ref, Str};
use skrifa::instance::Size;
use skrifa::outline::DrawSettings;
use skrifa::prelude::LocationRef;
use skrifa::raw::tables::cff::Cff;
use skrifa::raw::{TableProvider, TopLevelTable};
use std::hash::Hash;
use std::ops::DerefMut;
use std::sync::Arc;
use subsetter::GlyphRemapper;

use super::{CIDIdentifier, FontIdentifier, PDF_UNITS_PER_EM};
use crate::configure::ValidationError;
use crate::error::{KrillaError, KrillaResult};
use crate::geom::Rect;
use crate::replay::{Face, Glyphs};
use crate::serialize::SerializeContext;
use crate::stream::FilterStreamBuilder;
use crate::surface::Location;
use crate::text::outline::{glyph_path, OutlineBuilder};
use crate::text::Font;
use crate::text::GlyphId;
use crate::util::{stable_hash128, SliceExt};

const SUBSET_TAG_LEN: usize = 6;
pub(crate) const IDENTITY_H: &str = "Identity-H";
pub(crate) const CMAP_NAME: Name = Name(b"Custom");
pub(crate) const SYSTEM_INFO: SystemInfo = SystemInfo {
    registry: Str(b"Adobe"),
    ordering: Str(b"Identity"),
    supplement: 0,
};

pub(crate) type Cid = u16;

/// A shared function for CID fonts and Type3 fonts to write the cmap entries.
pub(crate) fn write_cmap_entry<G>(
    font: &Font,
    entry: Option<&(String, Option<Location>)>,
    sc: &mut SerializeContext,
    cmap: &mut UnicodeCmap<G>,
    g: G,
) where
    G: pdf_writer::types::GlyphId + Into<u32> + Copy,
{
    match entry {
        None => sc.register_validation_error(ValidationError::NoCodepointMapping(
            font.clone(),
            GlyphId::new(g.into()),
            None,
        )),
        Some((text, loc)) => {
            let mut invalid_codepoint = text.is_empty();
            let mut invalid_code = None;
            let mut private_unicode = None;

            for c in text.chars() {
                if matches!(c as u32, 0x0 | 0xFEFF | 0xFFFE) {
                    invalid_code = Some(c);
                    invalid_codepoint = true;
                }

                if matches!(c as u32, 0xE000..=0xF8FF | 0xF0000..=0xFFFFD | 0x100000..=0x10FFFD) {
                    private_unicode = Some(c);
                }
            }

            match invalid_code {
                Some(c) => sc.register_validation_error(ValidationError::InvalidCodepointMapping(
                    font.clone(),
                    GlyphId::new(g.into()),
                    c,
                    *loc,
                )),
                None if invalid_codepoint => sc.register_validation_error(
                    ValidationError::NoCodepointMapping(font.clone(), GlyphId::new(g.into()), *loc),
                ),
                _ => {}
            }

            if let Some(code) = private_unicode {
                sc.register_validation_error(ValidationError::UnicodePrivateArea(
                    font.clone(),
                    GlyphId::new(g.into()),
                    code,
                    *loc,
                ));
            }

            if !text.is_empty() {
                cmap.pair_with_multiple(g, text.chars());
            }
        }
    }
}

// The glyph header stores an exact box for a static outline.
fn glyph_ink(font: &Font, glyph: GlyphId, width: f32) -> Option<(f32, f32)> {
    use skrifa::raw::TableProvider;
    if !font.variation_coordinates().is_empty() {
        return None;
    }
    let face = font.font_ref();
    let (loca, glyf) = (face.loca(None).ok()?, face.glyf().ok()?);
    Some(match loca.get_glyf(skrifa::GlyphId::new(glyph.to_u32()), &glyf).ok()? {
        Some(g) => (g.x_max() as f32 - width, -(g.y_min() as f32)),
        None => (f32::NEG_INFINITY, f32::NEG_INFINITY),
    })
}

// An outline can stand for more than one source cluster. For example, some
// shapers draw a common Arabic base and add dots as separate marks. Readers
// without ActualText support need a distinct CID per meaning, even when the
// subset contains the outline only once. Allocate this only on a collision.
#[derive(Debug)]
struct ClusterCodes {
    primary: Vec<Cid>, // subset GID -> first CID
    outlines: Vec<u16>, // CID -> subset GID
    by_text: std::collections::HashMap<Cid, std::collections::HashMap<String, Cid>>,
}

/// A CID-keyed font.
#[derive(Debug)]
pub(crate) struct CIDFont {
    /// The _actual_ underlying OTF font of the CID-keyed font.
    font: Font,
    /// A mapper that maps GIDs from the original font to CIDs, i.e. the corresponding GID in the font
    /// subset. The subsetter will ensure that for CID-keyed CFF fonts, the CID-to-GID mapping
    /// will be the identity mapping, regardless of what the mapping was in the original font. This
    /// allows us to index both, CFF and glyf-based fonts, transparently using GIDs,
    /// instead of having to distinguish according to the underlying font. See section
    /// 9.7.4.2 for more information on how glyphs are indexed in a CID-keyed font.
    glyph_remapper: GlyphRemapper,
    clusters: Option<Box<ClusterCodes>>,
    // Direct map for previously verified one-byte ToUnicode entries.
    // Lazily allocated per subset. Zero denotes an unregistered CID.
    ascii: std::cell::OnceCell<Box<[std::cell::Cell<u32>;128]>>,
    /// A mapping from CIDs to their string in the original text.
    /// The subsetter assigns dense IDs. Some entries remain unmapped
    /// (notably .notdef) even when a higher ID already has a mapping.
    cmap_entries: Vec<Option<(String, Option<Location>)>>,
    /// The widths of the glyphs, _indexed by their CID_.
    widths: Vec<f32>,
    // Includes .notdef. A subset may start uniform and become mixed
    // when a new glyph (including a zero-width mark) is registered.
    uniform_widths: bool,
    // How far ink passes its advance and falls below the baseline, over
    // every glyph added so far. Absent when an outline has no plain box.
    ink: Option<(f32, f32)>,
    alias: std::cell::OnceCell<Ref>,
    is_empty: bool,
}

impl CIDFont {
    /// Create a new CID-keyed font.
    pub(crate) fn new(font: Font) -> CIDFont {
        // Always include the .notdef glyph. Will also always be included by the subsetter in
        // the glyph remapper.
        let widths = vec![font.advance_width(GlyphId::new(0)).unwrap_or(0.0)];

        Self {
            glyph_remapper: GlyphRemapper::new(),
            clusters: None,
            ascii: Default::default(),
            cmap_entries: Vec::new(),
            widths,
            uniform_widths: true,
            ink: Some((f32::NEG_INFINITY, f32::NEG_INFINITY)),
            font,
            alias: Default::default(),
            is_empty: true,
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.is_empty
    }

    pub(crate) fn font(&self) -> Font {
        self.font.clone()
    }

    // Note that this refers to the units per em in PDF (which is always 1000), and not the
    // units per em of the underlying font.
    pub(crate) fn units_per_em(&self) -> f32 {
        PDF_UNITS_PER_EM
    }

    /// The same font for recorded pages, under one or two references.
    pub(crate) fn record(&self) -> impl Iterator<Item = (Option<Ref>, Face)> + '_ {
        let em = self.font.units_per_em();
        std::iter::once((None, None)).chain(self.alias.get().map(|&id| (Some(id), Some(0x80)))).map(move |(id, short)| {
            let outline = |glyph: u16| glyph_path(self.font.clone(), GlyphId::new(glyph.into()));
            (id, Face {
                glyphs: Glyphs::Outlines(if let Some(codes) = &self.clusters {
                    let original: Vec<_> = self.glyph_remapper.remapped_gids().collect();
                    codes.outlines.iter().map(|&gid| outline(original[gid as usize])).collect()
                } else {
                    self.glyph_remapper.remapped_gids().map(outline).collect()
                }),
                widths: self.widths.iter().map(|w| w / em).collect(),
                em,
                short,
            })
        })
    }

    #[inline]
    pub(crate) fn widths(&self) -> &[f32] { &self.widths }

    /// Ink past the advance and below the baseline, in font units.
    #[inline]
    pub(crate) fn ink(&self) -> Option<(f32, f32)> {
        self.ink
    }

    #[inline]
    pub(crate) fn uniform_widths(&self) -> bool {
        self.uniform_widths
    }

    #[inline]
    pub(crate) fn get_cid(&self, glyph_id: GlyphId) -> Option<u16> {
        let gid = self.glyph_remapper.get(glyph_id.to_u32() as u16)?;
        Some(self.clusters.as_ref().map_or(gid, |c| c.primary[gid as usize]))
    }

    pub(crate) fn text_cid(&self, glyph_id: GlyphId, text: &str) -> Option<Cid> {
        let primary = self.get_cid(glyph_id)?;
        let alternate = self.clusters.as_ref()
            .and_then(|c| c.by_text.get(&primary))
            .and_then(|m| m.get(text));
        Some(alternate.copied().unwrap_or(primary))
    }

    pub(crate) fn register_cluster(&mut self, primary: Cid, text: &str, location: Option<Location>) {
        // CIDFontType0 needs identity CIDs. Reserve space for every possible
        // remaining original glyph before spending a code on a second reading.
        if primary == 0 || text.is_empty() || self.font.font_ref().glyf().is_err() {
            return;
        }
        let count = self.glyph_remapper.num_gids();
        let extra = self.widths.len() - usize::from(count);
        if extra + self.font.num_glyphs() as usize >= usize::from(u16::MAX) {
            return;
        }
        let codes = self.clusters.get_or_insert_with(|| Box::new(ClusterCodes {
            primary: (0..count).collect(),
            outlines: (0..count).collect(),
            by_text: Default::default(),
        }));
        let readings = codes.by_text.entry(primary).or_default();
        if readings.contains_key(text) { return; }
        let cid = self.widths.len() as Cid;
        readings.insert(text.to_owned(), cid);
        codes.outlines.push(codes.outlines[primary as usize]);
        self.widths.push(self.widths[primary as usize]);
        self.set_codepoints(cid, text.to_owned(), location);
    }

    #[inline]
    pub(crate) fn ascii_entries(&self) -> Option<&[std::cell::Cell<u32>; 128]> {
        self.ascii.get().map(Box::as_ref)
    }

    #[inline]
    pub(crate) fn verified_ascii(&self, glyph: GlyphId, b: u8) -> Option<u16> {
        let table = self
            .ascii
            .get_or_init(|| Box::new(std::array::from_fn(|_| std::cell::Cell::new(0))));
        let slot = table.get(b as usize)?;
        let pair = slot.get();
        if pair != 0 && (pair >> 16) == glyph.to_u32() {
            return Some(pair as u16);
        }
        let cid = self.get_cid(glyph)?;
        if cid == 0 || self.get_codepoints(cid)?.as_bytes() != [b] {
            return None;
        }
        slot.set((glyph.to_u32() << 16) | u32::from(cid));
        Some(cid)
    }

    /// Add a new glyph (if it has not already been added) and return its CID.
    #[inline]
    pub(crate) fn add_glyph(&mut self, glyph_id: GlyphId) -> Cid {
        self.is_empty = false;

        let new_id = self
            .glyph_remapper
            .remap(u16::try_from(glyph_id.to_u32()).unwrap());

        let new_id = if let Some(codes) = &mut self.clusters {
            if let Some(&cid) = codes.primary.get(new_id as usize) { return cid; }
            let cid = self.widths.len() as Cid;
            codes.primary.push(cid);
            codes.outlines.push(new_id);
            cid
        } else {
            new_id
        };

        // The first use of an outline adds its width.
        if new_id as usize >= self.widths.len() {
            let width = self.font.advance_width(glyph_id).unwrap_or(0.0);
            self.uniform_widths &= width == self.widths[0];
            self.widths.push(width);
            self.ink = self.ink.and_then(|(right, below)| {
                let (r, b) = glyph_ink(&self.font, glyph_id, width)?;
                Some((right.max(r), below.max(b)))
            });
        }

        new_id
    }

    #[inline]
    pub(crate) fn get_codepoints(&self, cid: Cid) -> Option<&str> {
        self.cmap_entries.get(cid as usize)?.as_ref().map(|s| s.0.as_str())
    }

    #[inline]
    pub(crate) fn set_codepoints(&mut self, cid: Cid, text: String, location: Option<Location>) {
        let index = cid as usize;
        if index >= self.cmap_entries.len() {
            self.cmap_entries.resize_with(index + 1, || None);
        }
        if let Some((old,_)) = &self.cmap_entries[index] {
            if let [b] = old.as_bytes() {
                if let Some(slot) = self.ascii.get().and_then(|t|t.get(*b as usize)) {
                    slot.set(0);
                }
            }
        }
        self.cmap_entries[index] = Some((text, location));
    }

    // Space for .notdef plus 127 glyphs. Returning to Identity-H
    // never changes a reference or a code on a completed page.
    pub(crate) fn can_encode_short(&self) -> bool {
        self.widths.len() <= super::SHORT_CAPACITY && self.font.supports_short_codes()
    }

    pub(crate) fn use_short_codes(&self, volume: &mut u16, n: usize) -> bool {
        if !self.can_encode_short() {
            return false;
        }
        if self.alias.get().is_some() {
            return true;
        }
        // Only pay for an extra CMap after one page demonstrates
        // enough uniform text. Later pages reuse that same mapping.
        *volume = volume.saturating_add(n as u16);
        *volume >= 1024
    }

    pub(crate) fn compact_face(&self, sc: &mut SerializeContext) -> crate::resource::Font {
        use crate::resource::Resource;
        crate::resource::Font::new(*self.alias.get_or_init(|| sc.new_ref()))
    }

    pub(crate) fn identifier(&self) -> FontIdentifier {
        FontIdentifier::Cid(CIDIdentifier(self.font.clone()))
    }

    pub(crate) fn serialize(
        &self,
        sc: &mut SerializeContext,
        root_ref: Ref,
    ) -> KrillaResult<Chunk> {
        let mut chunk = Chunk::new();

        let cid_ref = sc.new_ref();
        let descriptor_ref = sc.new_ref();
        let cmap_ref = sc.new_ref();
        let cid_set_ref = sc.new_ref();
        let data_ref = sc.new_ref();

        let glyph_remapper = &self.glyph_remapper;

        let is_glyf = self.font.font_ref().glyf().is_ok();
        let is_cff = self.font.font_ref().cff().is_ok();
        let is_cff2 = self.font.font_ref().cff2().is_ok();

        if !is_glyf && !is_cff && !is_cff2 {
            return Err(KrillaError::Font(
                self.font.clone(),
                "font is missing an outline table".to_string(),
            ));
        }

        // OS/2 fsType has a few bits that describe which kind of license the font has. Of
        // particular interest is bit 2 "Restricted License embedding", which places restrictions on
        // font embedding that are incompatible with some PDF standards.
        //
        // The OpenType spec intended for the different bits to be mutually exclusive. However, some
        // fonts have multiple of the bits sets. The OpenType spec was thus adjusted to require
        // mutual exclusion, allowing applications to assume the least-restrictive specified
        // variant. Specifically, it also clarifies that "For Restricted License embedding to take
        // effect, the Embedding permissions sub-field must have the value 2 (that is, only bit 1 is
        // set)."
        //
        // Hence, we are not checking `fsType & 2 != 0` (as would be usual for bit flags),
        // but rather `fsType & 0xF == 2`.
        if self
            .font
            .font_ref()
            .os2()
            .is_ok_and(|os2| os2.fs_type() & 0xF == 2)
        {
            sc.register_validation_error(ValidationError::RestrictedLicense(self.font.clone()));
        }

        let program = subset_font(self.font.clone(), glyph_remapper)?;
        let global_bbox = program.bbox;
        let font_stream = FilterStreamBuilder::new_from_deflated(&program.deflated)
            .finish(&sc.serialize_settings());

        let base_font = base_font_name(&self.font, &self.glyph_remapper);
        let base_font_type0 = if is_cff {
            format!("{base_font}-{IDENTITY_H}")
        } else {
            base_font.clone()
        };

        chunk
            .type0_font(root_ref)
            .base_font(Name(base_font_type0.as_bytes()))
            .encoding_predefined(Name(IDENTITY_H.as_bytes()))
            .descendant_font(cid_ref)
            .to_unicode(cmap_ref);

        if let Some(&alias) = self.alias.get() {
            let (enc, first) = sc.compact_encoding();
            if first {
                let program = br"/CIDInit /ProcSet findresource begin
12 dict begin
begincmap
/CIDSystemInfo << /Registry (Adobe) /Ordering (Identity) /Supplement 0 >> def
/CMapName /FW2 def
/CMapType 1 def
/WMode 0 def
1 begincodespacerange
<80> <FF>
endcodespacerange
1 begincidrange
<80> <FF> 0
endcidrange
endcmap
CMapName currentdict /CMap defineresource pop
end
end
";
                let encoded = FilterStreamBuilder::cmap(program, &sc.serialize_settings());
                let mut map = chunk.cmap(enc, encoded.encoded_data());
                encoded.write_filters(map.deref_mut().deref_mut());
                map.name(Name(b"FW2"))
                    .system_info(SYSTEM_INFO)
                    .writing_mode(WMode::Horizontal);
            }
            let map_id = sc.new_ref();
            chunk
                .type0_font(alias)
                .base_font(Name(base_font.as_bytes()))
                .encoding_cmap(enc)
                .descendant_font(cid_ref)
                .to_unicode(map_id);
            let mut cmap = UnicodeCmap::<u8>::new(CMAP_NAME, SYSTEM_INFO);
            let used = self.widths.len().min(super::SHORT_CAPACITY) as u16;
            for code in [|g| g as u8, super::short_code] as [fn(u16) -> u8; 2] {
                for g in 1..used {
                    if let Some(text) = self.get_codepoints(g).filter(|s| !s.is_empty()) {
                        cmap.pair_with_multiple(code(g), text.chars());
                    }
                }
            }
            let raw = cmap.finish();
            let encoded = FilterStreamBuilder::cmap(&raw, &sc.serialize_settings());
            let mut map = chunk.cmap(map_id, encoded.encoded_data());
            encoded.write_filters(map.deref_mut().deref_mut());
            map.writing_mode(WMode::Horizontal);
        }

        let outline_map = self.clusters.as_ref().map(|codes| {
            let id = sc.new_ref();
            let bytes: Vec<_> = codes.outlines.iter().flat_map(|n| n.to_be_bytes()).collect();
            let encoded = FilterStreamBuilder::cmap(&bytes, &sc.serialize_settings());
            let mut stream = chunk.stream(id, encoded.encoded_data());
            encoded.write_filters(stream.deref_mut());
            id
        });
        let mut cid = chunk.cid_font(cid_ref);
        cid.subtype(if is_cff {
            CidFontType::Type0
        } else {
            CidFontType::Type2
        });
        cid.base_font(Name(base_font.as_bytes()));
        cid.system_info(SYSTEM_INFO);
        cid.font_descriptor(descriptor_ref);
        let to_pdf_units = |v: f32| v / self.font.units_per_em() * self.units_per_em();
        let compact = sc.has_row_templates();
        // Only replace an explicit width with an integral DW. Some readers
        // parse DW as an integer even when individual widths are fractional.
        let width = to_pdf_units(self.widths[0]);
        let default = if compact && self.uniform_widths && width > 0. && width.fract() == 0. {
            width
        } else {
            0.
        };
        cid.default_width(default);
        if let Some(id) = outline_map {
            cid.cid_to_gid_map_stream(id);
        } else if !is_cff {
            cid.cid_to_gid_map_predefined(Name(b"Identity"));
        }

        if default == 0. {
            let mut writer = cid.widths();
            let mut first = 0;
            let mut pending = 0;
            for (w, group) in self.widths.group_by_key(|&w| w) {
                let end = first + group.len();
                // A contiguous list pays for its first CID only. Break the
                // list at default widths and runs worth encoding as ranges.
                if !compact || w == 0. || group.len() >= 4 {
                    if pending < first {
                        writer.consecutive(pending as u16,
                            self.widths[pending..first].iter().copied().map(to_pdf_units));
                    }
                    if w != 0. {
                        writer.same(first as u16, (end - 1) as u16, to_pdf_units(w));
                    }
                    pending = end;
                }
                first = end;
            }
            if pending < first {
                writer.consecutive(pending as u16,
                    self.widths[pending..first].iter().copied().map(to_pdf_units));
            }
            writer.finish();
        }
        cid.finish();

        // The only reason we write this in the first place is that PDF/A-1b requires
        // a CIDSet.
        if !sc.serialize_settings().pdf_version().deprecates_cid_set() {
            let bits;
            let cid_set_data = if self.clusters.is_some() {
                bits = cid_bits(self.widths.len());
                &bits[..]
            } else {
                program.cid_set()
            };
            let cid_stream = FilterStreamBuilder::new_from_deflated(cid_set_data)
                .finish(&sc.serialize_settings());
            let mut cid_set = chunk.stream(cid_set_ref, cid_stream.encoded_data());
            cid_stream.write_filters(cid_set.deref_mut());
            cid_set.finish();
            cid_stream.finish();
        }

        let mut flags = FontFlags::empty();
        flags.set(
            FontFlags::SERIF,
            self.font
                .postscript_name()
                .is_some_and(|n| n.contains("Serif")),
        );
        flags.set(FontFlags::FIXED_PITCH, self.font.is_monospaced());
        flags.set(FontFlags::ITALIC, self.font.italic_angle() != 0.0);
        flags.insert(FontFlags::SYMBOLIC);
        flags.insert(FontFlags::SMALL_CAP);

        let bbox = {
            Rect::from_ltrb(
                to_pdf_units(global_bbox.left()),
                to_pdf_units(global_bbox.top()),
                to_pdf_units(global_bbox.right()),
                to_pdf_units(global_bbox.bottom()),
            )
            .unwrap()
        }
        .to_pdf_rect();

        let italic_angle = self.font.italic_angle();
        let ascender = to_pdf_units(self.font.ascent());
        let descender = to_pdf_units(self.font.descent());
        let cap_height = self.font.cap_height().map(to_pdf_units).unwrap_or(ascender);
        let stem_v = 10.0 + 0.244 * (self.font.weight() - 50.0);

        let mut font_descriptor = chunk.font_descriptor(descriptor_ref);
        font_descriptor
            .name(Name(base_font.as_bytes()))
            .flags(flags)
            .bbox(bbox)
            .italic_angle(italic_angle)
            .ascent(ascender)
            .descent(descender)
            .cap_height(cap_height)
            .stem_v(stem_v);

        if !sc.serialize_settings().pdf_version().deprecates_cid_set() {
            font_descriptor.cid_set(cid_set_ref);
        }

        if is_cff {
            font_descriptor.font_file3(data_ref);
        } else {
            font_descriptor.font_file2(data_ref);
        }

        font_descriptor.finish();

        let cmap = {
            let mut cmap = if cfg!(feature = "chrome-print")
                && matches!(sc.serialize_settings().validator(), crate::configure::Validator::None)
            {
                UnicodeCmap::compact(CMAP_NAME)
            } else {
                UnicodeCmap::new(CMAP_NAME, SYSTEM_INFO)
            };

            // For the .notdef glyph, it's fine if no mapping exists, since it is included
            // even if it was not referenced in the text.
            for g in 1..self.widths.len() as u16 {
                let entry = self.cmap_entries.get(g as usize).and_then(Option::as_ref);
                write_cmap_entry(&self.font, entry, sc, &mut cmap, g);
            }

            cmap
        };

        let cmap_stream = cmap.finish();
        // CMap programs are PDF streams too. Only their transport encoding
        // changes. Preserve the Unicode sequences and writing mode verbatim.
        let encoded = FilterStreamBuilder::cmap(&cmap_stream, &sc.serialize_settings());
        let mut cmap = chunk.cmap(cmap_ref, encoded.encoded_data());
        encoded.write_filters(cmap.deref_mut().deref_mut());
        cmap.writing_mode(WMode::Horizontal);
        cmap.finish();

        let mut stream = chunk.stream(data_ref, font_stream.encoded_data());
        font_stream.write_filters(stream.deref_mut());
        if is_cff {
            stream.pair(Name(b"Subtype"), Name(b"CIDFontType0C"));
        }

        stream.finish();

        Ok(chunk)
    }
}

/// Create a tag for a font subset.
pub(crate) fn subset_tag<T: Hash>(data: &T) -> String {
    const BASE: u128 = 26;
    let mut hash = stable_hash128(data);
    let mut letter = [b'A'; SUBSET_TAG_LEN];
    for l in letter.iter_mut() {
        *l = b'A' + (hash % BASE) as u8;
        hash /= BASE;
    }
    std::str::from_utf8(&letter).unwrap().to_string()
}

pub(crate) fn base_font_name<T: Hash>(font: &Font, data: &T) -> String {
    const REST_LEN: usize = SUBSET_TAG_LEN + 1 + 1 + IDENTITY_H.len();

    let postscript_name = font.postscript_name().unwrap_or("unknown");
    let max_len = 127 - REST_LEN;
    let trimmed = &postscript_name[..postscript_name.len().min(max_len)];
    let subset_tag = subset_tag(&data);

    format!("{subset_tag}+{trimmed}")
}

// Store the final immutable program instead of an uncompressed
// parsed face. Resource ids, encoding filters, ToUnicode and CIDs
// are still produced by the requesting PDF.
struct FontProgram {
    deflated: Vec<u8>,
    cid_set: std::sync::OnceLock<Box<[u8]>>,
    glyphs: u32,
    bbox: Rect,
    source_len: usize,
}

impl FontProgram {
    // The subsetter assigns consecutive CIDs starting at zero. This bitset
    // belongs to the subset. PDF object IDs, ASCII wrapping and ToUnicode
    // remain document-local. PDF versions that omit CIDSet never build it.
    fn cid_set(&self) -> &[u8] {
        self.cid_set.get_or_init(|| cid_bits(self.glyphs as usize))
    }
}

fn cid_bits(count: usize) -> Box<[u8]> {
    let mut bits = vec![0xff; count.div_ceil(8)];
    if count % 8 != 0 {
        bits[count / 8] = !(0xff >> (count % 8));
    }
    crate::stream::deflate_encode(&bits).into_boxed_slice()
}

// Only immutable font programs can cross workers. Each local cache owns
// its entries. The index holds weak references and cannot pin a font.
struct CachedSubset {
    font: Font,
    ids: Vec<u16>,
    value: Arc<FontProgram>,
}

impl CachedSubset {
    fn matches(&self, font: &Font, remap: &GlyphRemapper) -> bool {
        std::ptr::eq(self.font.font_bytes(), font.font_bytes())
            && self.font.index() == font.index()
            && self.font.variation_coordinates() == font.variation_coordinates()
            && self.ids.iter().copied().eq(remap.remapped_gids())
    }
}

const MAX_PROGRAM_BYTES: usize = 128 * 1024;

type Bucket = std::sync::Mutex<Vec<std::sync::Weak<CachedSubset>>>;

fn subset_bucket(font: &Font, remap: &GlyphRemapper) -> &'static Bucket {
    use std::hash::Hasher;
    static INDEX: [Bucket; 16] = [const { Bucket::new(Vec::new()) }; 16];
    let mut key = rustc_hash::FxHasher::default();
    key.write_usize(font.font_bytes().as_ptr() as usize);
    for id in remap.remapped_gids() {
        key.write_u16(id);
    }
    // The hash only selects a bucket. Always verify the entire key.
    &INDEX[Hasher::finish(&key) as usize % INDEX.len()]
}

fn lookup_subset(
    bucket: &Bucket,
    font: &Font,
    remap: &GlyphRemapper,
    insert: Option<&Arc<CachedSubset>>,
) -> Option<Arc<CachedSubset>> {
    // Never wait on another worker. Subsetting, compression and layout
    // all run outside this critical section.
    let mut slots = bucket.try_lock().ok()?;
    for cached in slots.iter().rev().filter_map(std::sync::Weak::upgrade) {
        if cached.matches(font, remap) {
            return Some(cached);
        }
    }
    if let Some(entry) = insert {
        slots.retain(|w| w.strong_count() != 0);
        if slots.len() >= 8 {
            slots.remove(0);
        }
        slots.push(Arc::downgrade(entry));
    }
    None
}

#[cfg_attr(feature = "comemo", comemo::memoize)]
fn subset_font(font: Font, glyph_remapper: &GlyphRemapper) -> KrillaResult<Arc<FontProgram>> {
    thread_local! {
        static PROGRAMS: std::cell::RefCell<Vec<Arc<CachedSubset>>> =
            const { std::cell::RefCell::new(Vec::new()) };
    }
    if font.font_bytes().len() > 1024 * 1024 || glyph_remapper.remapped_gids().size_hint().0 > 512 {
        return build_subset(font, glyph_remapper, false);
    }
    if let Some(hit) = PROGRAMS.with_borrow(|entries| {
        entries
            .iter()
            .rev()
            .find(|e| e.matches(&font, glyph_remapper))
            .map(|e| e.value.clone())
    }) {
        return Ok(hit);
    }
    let bucket = subset_bucket(&font, glyph_remapper);
    let entry = if let Some(hit) = lookup_subset(bucket, &font, glyph_remapper, None) {
        hit
    } else {
        let value = build_subset(font.clone(), glyph_remapper, true)?;
        if value.source_len > MAX_PROGRAM_BYTES || value.deflated.len() > MAX_PROGRAM_BYTES {
            return Ok(value);
        }
        let new = Arc::new(CachedSubset {
            font,
            ids: glyph_remapper.remapped_gids().collect(),
            value,
        });
        // Another worker may have finished the same subset in the meantime.
        lookup_subset(bucket, &new.font, glyph_remapper, Some(&new)).unwrap_or(new)
    };
    let value = entry.value.clone();
    PROGRAMS.with_borrow_mut(|entries| {
        // Keep the original six source fonts and byte budget.
        // Small programs for different glyph orders may share a face.
        let mut remaining = 6 * MAX_PROGRAM_BYTES - value.deflated.len();
        let mut sources = [std::ptr::null(); 6];
        sources[0] = entry.font.font_bytes().as_ptr();
        let mut count = 1;
        let keep = entries
            .iter()
            .rev()
            .take(31)
            .take_while(|cached| {
                let ptr = cached.font.font_bytes().as_ptr();
                if !sources[..count].contains(&ptr) {
                    if count == sources.len() {
                        return false;
                    }
                    sources[count] = ptr;
                    count += 1;
                }
                if cached.value.deflated.len() > remaining {
                    return false;
                }
                remaining -= cached.value.deflated.len();
                true
            })
            .count();
        let discard = entries.len() - keep;
        entries.drain(..discard);
        entries.push(entry);
    });
    Ok(value)
}

fn build_subset(
    font: Font,
    glyph_remapper: &GlyphRemapper,
    cacheable: bool,
) -> KrillaResult<Arc<FontProgram>> {
    let mut bbox: Option<Rect> = None;

    let variation_coordinates = font
        .variation_coordinates()
        .iter()
        .map(|v| (subsetter::Tag::new(v.0.get()), v.1.get()))
        .collect::<Vec<_>>();
    let font = subsetter::subset_with_variations(
        font.font_data().as_ref(),
        font.index(),
        &variation_coordinates,
        glyph_remapper,
    )
    .map_err(|e| KrillaError::Font(font.clone(), format!("failed to subset font: {e}")))
    .and_then(|data| {
        Font::new(Arc::new(data).into(), 0).ok_or(KrillaError::Font(
            font.clone(),
            "failed to subset font".to_string(),
        ))
    })?;
    let global_bbox = font.bbox();

    // The descriptor needs the union of the same unhinted path bounds
    // as the outline writer. Reuse the path storage within this subset.
    let outlines = font.outline_glyphs();
    let mut builder = OutlineBuilder::new();
    for g in 0..font.num_glyphs() {
        if let Some(outline) = outlines.get(skrifa::GlyphId::new(g)) {
            let _ = outline.draw(
                DrawSettings::unhinted(Size::unscaled(), LocationRef::default()),
                &mut builder,
            );
            if let Some(bounds) = builder.take_bounds() {
                let bounds = Rect::from_tsp(bounds);
                match &mut bbox {
                    Some(rect) => rect.expand(&bounds),
                    None => bbox = Some(bounds),
                }
            }
        }
    }

    let bytes = font.font_data();
    let data = bytes.as_ref();
    // CFF files embed only the CFF table. Compress once on a miss.
    let face = skrifa::FontRef::new(data).map_err(|_| {
        KrillaError::Font(font.clone(), "failed to read font subset".to_string())
    })?;
    let slim = super::slim::slim(data);
    let embedded = face.data_for_tag(Cff::TAG).map_or(slim.as_deref().unwrap_or(data), |cff| cff.as_bytes());
    Ok(Arc::new(FontProgram {
        deflated: crate::stream::deflate_subset(embedded, cacheable && data.len() <= MAX_PROGRAM_BYTES),
        cid_set: Default::default(),
        glyphs: font.num_glyphs(),
        bbox: bbox.unwrap_or(global_bbox),
        source_len: data.len(),
    }))
}
