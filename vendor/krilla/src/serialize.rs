use std::cell::{OnceCell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::num::NonZeroU16;
use std::ops::{Deref, DerefMut};
use std::rc::Rc;
use std::sync::Arc;

use indexmap::IndexMap;
use pdf_writer::types::{StructRole, StructRole2};
use pdf_writer::writers::{OutputIntent, StructTreeRoot};
use pdf_writer::{Chunk, Finish, Limits, Name, Pdf, Ref, Str, TextStr};

use crate::chunk_container::{ChunkContainer, ChunkContainerFn};
use crate::color::{CieBasedColorSpace, DeviceColorSpace, SpecialColorSpace};
use crate::configure::validate::ValidationStore;
use crate::configure::{Configuration, PdfVersion, ValidationError, Validator};
use crate::error::{KrillaError, KrillaResult};
use crate::geom::Size;
use crate::graphics::color::{rgb, ColorSpace};
use crate::graphics::icc::{ICCBasedColorSpace, ICCProfile};
#[cfg(feature = "raster-images")]
use crate::graphics::image::Image;
use crate::graphics::separation::SeparationColorSpace;
use crate::interactive::destination::{NamedDestination, XyzDestination};
use crate::interchange::embed::EmbeddedFile;
use crate::interchange::metadata::Metadata;
use crate::interchange::outline::Outline;
use crate::interchange::tagging::{AnnotationIdentifier, PageTagIdentifier, TagTree};
use crate::page::{InternalPage, PageLabel, PageLabelContainer};
#[cfg(feature = "pdf")]
use crate::pdf::{PdfDocument, PdfSerializerContext};
use crate::replay::{Piece, Recorded, Sheet};
use crate::resource;
use crate::resource::{Resource, Resourceable};
use crate::surface::{Location, Surface};
use crate::text::GlyphId;
use crate::text::{Font, FontContainer, FontIdentifier};
use crate::util::{Deferred, SipHashable};

/// Settings that should be applied when creating a PDF document.
#[derive(Clone, Debug)]
pub struct SerializeSettings {
    /// Whether content streams should be compressed. Leads to significantly smaller file sizes,
    /// but also longer running times. It is highly recommended that you set this to `true`.
    pub compress_content_streams: bool,
    /// Whether device-independent colors should be used instead of
    /// device-dependent ones.
    ///
    /// Note that this value might be overridden depending on which validator
    /// you use. For example, when exporting to PDF/A, this value will be set to
    /// true, regardless of what value will be passed.
    pub no_device_cs: bool,
    /// Whether the PDF should be ASCII-compatible, i.e. only consist of
    /// characters in the ASCII range.
    ///
    /// Note that this only on a best-effort basis. For example, XMP metadata always
    /// contains a binary marker. In addition to that, some validators,
    /// like PDF/A, require that the file header be a binary marker, meaning
    /// that the header itself will not be ASCII-compatible. Finally, embedded PDFs will
    /// be embedded as is and not re-encoded with ASCII-compatible encoding.
    pub ascii_compatible: bool,
    /// Whether the PDF should include XMP metadata.
    ///
    /// Note that this value might be overridden depending on which validator
    /// you use. For example, when exporting to PDF/A, this value will be set to
    /// true, regardless of what value will be passed.
    pub xmp_metadata: bool,
    /// The ICC profile that should be used for CMYK colors
    /// when `no_device_cs` is enabled.
    ///
    /// This is usually not required, but it is for example required when exporting
    /// to PDF/A and using a CMYK color, since they have to be device-independent.
    pub cmyk_profile: Option<ICCProfile<4>>,
    /// A validator and PDF version used for export.
    ///
    /// In case validation fails, export will fail, and a list of validation errors that
    /// occurred will be returned instead of the PDF.
    ///
    /// **Important**: Make sure to carefully read the documentation of the [`validate`] module
    /// before using this feature! Just setting a validator might not be enough to ensure that
    /// your output conforms to the given standard, as some requirements are semantic in nature
    /// and cannot possibly be verified by krilla!
    ///
    /// However, as long as you carefully read and follow the documentation,
    /// you can be certain that the resulting document will conform to the standard (unless there
    /// is a bug).
    ///
    /// [`validate`]: crate::configure::validate
    pub configuration: Configuration,
    /// Whether to enable the creation of tagged documents. See the module documentation
    /// of [`tagging`] for more information about tagged PDF documents.
    ///
    /// Note that enabling this does not automatically make your documents tagged, as tagging implies
    /// enriching the document with semantic information, which krilla cannot do
    /// for you, since it's content-agnostic. All this setting does is to allow you
    /// to dynamically disable tagging if you wish to do so. This allows you to write
    /// your code primarily with tagging in mind, but still allows you to
    /// disable it dynamically, without having to make any changes to your code.
    ///
    /// Note that this value might be overridden depending on which validator
    /// you use. For example, when exporting with PDF/UA, this value will always
    /// be set to `true`.
    ///
    /// [`tagging`]: crate::interchange::tagging
    pub enable_tagging: bool,
    /// A function that should be used to render SVG glyphs. If you don't need this, yu can
    /// just use the default function which doesn't render them at all. If you do want this, it
    /// is recommended that you use the function provided by the `krilla-svg` crate.
    pub render_svg_glyph_fn: RenderSvgGlyphFn,
    /// Keep finished pages for `Document::finish_replay`. No PDF can be written.
    #[doc(hidden)]
    pub record: bool,
}

pub type RenderSvgGlyphFn = fn(&[u8], rgb::Color, GlyphId, (f32, f32), &mut Surface) -> Option<()>;

impl SerializeSettings {
    pub(crate) fn pdf_version(&self) -> PdfVersion {
        self.configuration.version()
    }

    pub(crate) fn validator(&self) -> Validator {
        self.configuration.validator()
    }
}

impl Default for SerializeSettings {
    fn default() -> Self {
        Self {
            ascii_compatible: false,
            compress_content_streams: true,
            no_device_cs: false,
            xmp_metadata: true,
            cmyk_profile: None,
            configuration: Configuration::new(),
            enable_tagging: true,
            render_svg_glyph_fn: |_, _, _, _, _| None,
            record: false,
        }
    }
}

pub(crate) enum PageInfo {
    /// A page built with krilla.
    Krilla {
        /// The reference of the page in the chunk.
        ref_: Ref,
        /// The page size, necessary so that we can convert from PDF coordinates to
        /// krilla coordinates.
        surface_size: Size,
        /// The refs of the annotations that are used by that page, and optionally
        /// a ref to their struct parent in the tag tree.
        ///
        /// Note that this will be empty be default when adding a new `PageInfo` to
        /// `page_infos` in `SerializeContext`, and only once we actually serialize
        /// the page will the annotations be populated.
        annotations: Vec<(Ref, OnceCell<Ref>)>,
    },
    /// A page embedded from an external PDF file.
    #[allow(dead_code)]
    Pdf { ref_: Ref, size: Size },
}

impl PageInfo {
    pub(crate) fn ref_(&self) -> Ref {
        match self {
            PageInfo::Krilla { ref_, .. } => *ref_,
            PageInfo::Pdf { ref_, .. } => *ref_,
        }
    }

    pub(crate) fn size(&self) -> Size {
        match self {
            PageInfo::Krilla { surface_size, .. } => *surface_size,
            PageInfo::Pdf { size, .. } => *size,
        }
    }

    pub(crate) fn annotations(&self) -> &[(Ref, OnceCell<Ref>)] {
        match self {
            PageInfo::Krilla { annotations, .. } => annotations,
            PageInfo::Pdf { .. } => &[],
        }
    }

    pub(crate) fn annotations_mut(&mut self) -> &mut [(Ref, OnceCell<Ref>)] {
        match self {
            PageInfo::Krilla { annotations, .. } => annotations,
            PageInfo::Pdf { .. } => &mut [],
        }
    }
}

enum StructParentElement {
    /// The index of the page and the number of marked content IDs present on that page.
    Page(usize, i32),
    /// The index of the page where the annotation is present, as well as the index of the
    /// annotation within that one page.
    Annotation(AnnotationIdentifier),
}

#[derive(Debug)]
pub(crate) enum MaybeDeviceColorSpace {
    DeviceRgb,
    DeviceGray,
    DeviceCMYK,
    ColorSpace(resource::ColorSpace),
}

/// The serializer context is more or less the core piece of krilla. It is passed around
/// throughout pretty much the whole conversion process, and contains all mutable state
/// that is needed when writing a PDF file. This includes for example:
/// - Storing all chunks that are produced.
/// - The mappings from OTF fonts to CID/Type 3 fonts.
/// - Annotations used in the document.
///   etc.
pub(crate) struct SerializeContext {
    pub(crate) recorded: Option<Recorded>,
    pub(crate) row_forms: Option<Box<RowForms>>,
    /// Bullet radius, how many were drawn and the shared outline.
    pub(crate) discs: Vec<(u32, u32, Option<resource::XObject>)>,
    pub(crate) compressor: Option<crate::page::Compressor>,
    /// The ref of the page tree.
    page_tree_ref: Ref,
    /// PDF 2.0 namespaces.
    pub(crate) pdf2_ns: Pdf2Namespaces,
    /// All global objects, such as PDF fonts, that are populated over time.
    pub(crate) global_objects: GlobalObjects,
    /// Information for each page written so far, index by the page index.
    page_infos: Vec<PageInfo>,
    /// Keep track of object hashes and their corresponding reference. This is used for
    /// caching, so that for example same images will not be embedded twice in the document.
    cached_mappings: HashMap<u128, Ref>,
    #[cfg(feature = "raster-images")]
    gradient_sheets: Vec<crate::graphics::image::Sheet>,
    /// The current ref in use. All serializers should use the `new_ref` method (which indirectly
    /// is based on this field) to generate a new Ref, instead of creating one manually with
    /// `Ref::new`.
    pub(crate) cur_ref: Ref,
    /// Collect all chunks that are generated as part of the PDF writing process.
    pub(crate) chunk_container: ChunkContainer,
    /// All validation errors that are collected as part of the export process.
    validation_errors: Vec<ValidationError>,
    /// Settings used for serialization.
    serialize_settings: Arc<SerializeSettings>,
    /// The limits created as part of the serialization process. In principle, we could
    /// just keep track of this in `ChunkContainer`, where all used chunks are stored.
    /// The only reason why `SerializeContext` needs to know about them is that we also
    /// need to merge limits from postscript functions, which are not directly accessible
    /// from the chunk they are written to.
    limits: Limits,
    /// Additional information stored during serialization that allows us to
    /// raise standards errors later.
    validation_store: ValidationStore,
    /// The current location, if set.
    pub(crate) location: Option<Location>,
    /// Where the pattern cell being drawn starts, see `Surface::cell_builder`.
    pub(crate) cell: Option<crate::geom::Transform>,
}

// Limit admission independently of the number of pages. Every lookup
// compares the complete, ordered drawing commands, including the fills.
#[derive(Default)]
pub(crate) struct RowForms {
    pub(crate) stitched: bool,
    pub(crate) has_cell_forms: bool,
    pub(crate) large_row_stream: bool,
    prefix: Option<(Box<[u8]>, Ref)>,
    pub(crate) matrices: [Option<((u32, i32, bool, Option<u32>), pdf_writer::Content)>; 32],
    pub(crate) placements: [Option<crate::content::CellPlan>; 16],
    pub(crate) phrases: [Option<crate::content::Phrase>; 16],
    heading: Option<Box<Heading>>,
    short_encoding: Option<Ref>,
    resources: Vec<(Ref, Box<[Ref]>, Ref)>,
    margin_sample: Vec<u8>,
    margin_id: Option<Ref>,
    missed_margin: bool,
    counter_parts: HashMap<Box<[u8]>, Ref>,
    bands: HashMap<Box<[crate::content::RectOp]>, (u8, Option<resource::RowForm>)>,
    dictionary: Option<Ref>,
    ids: Vec<Ref>,
    pub(crate) pending: Vec<PendingRow>,
}

pub(crate) struct MarginPlan {
    pub(crate) start: usize,
    pub(crate) refs: Vec<Ref>,
    pub(crate) pending: Vec<(Ref, std::ops::Range<usize>)>,
}

impl MarginPlan {
    fn add(&mut self, id: Ref, fresh: bool, bytes: std::ops::Range<usize>) {
        self.refs.push(id);
        if fresh {
            self.pending.push((id, bytes));
        }
    }
}

// One bounded candidate per document. Compare actual font references,
// since the same resource name can refer to different subsets on each page.
struct Heading {
    x: f32,
    setup: Box<[u8]>,
    glyphs: Box<[u8]>,
    fonts: Box<[Ref]>,
    form: Option<resource::RowForm>,
}

pub(crate) struct PendingRow {
    fonts: Box<[Ref]>,
    id: Ref,
    bbox: pdf_writer::Rect,
    data: Vec<u8>,
}

impl PendingRow {
    pub(crate) fn write(self, chunk: &mut Chunk) {
        let bytes = crate::stream::deflate_member(&self.data, 0);
        let mut form = chunk.form_xobject(self.id, &bytes);
        form.filter(pdf_writer::Filter::FlateDecode);
        form.bbox(self.bbox);
        let mut resources = form.resources();
        if !self.fonts.is_empty() {
            let mut dict = resources.fonts();
            for (index, &id) in self.fonts.iter().enumerate() {
                dict.pair(Name(format!("f{index}").as_bytes()), id);
            }
        }
        resources.finish();
        form.finish();
    }
}

impl SerializeContext {
    pub(crate) fn new(mut serialize_settings: SerializeSettings) -> Self {
        // Override flags as required by the validator
        serialize_settings.no_device_cs |= serialize_settings.validator().requires_no_device_cs();
        serialize_settings.enable_tagging |= serialize_settings.validator().requires_tagging();
        serialize_settings.xmp_metadata |= serialize_settings.validator().xmp_metadata();

        let mut cur_ref = Ref::new(1);
        let page_tree_ref = cur_ref.bump();
        let pdf2_ns = Pdf2Namespaces {
            ssn_ref: cur_ref.bump(),
            krilla_ref: cur_ref.bump(),
        };

        Self {
            recorded: serialize_settings.record.then(Recorded::default),
            compressor: None,
            row_forms: None,
            cell: None,
            discs: Vec::new(),
            cached_mappings: HashMap::new(),
            #[cfg(feature = "raster-images")]
            gradient_sheets: Vec::new(),
            pdf2_ns,
            global_objects: GlobalObjects::default(),
            cur_ref,
            chunk_container: ChunkContainer::new(),
            page_tree_ref,
            page_infos: vec![],
            location: None,
            validation_errors: vec![],
            serialize_settings: Arc::new(serialize_settings),
            limits: Limits::new(),
            validation_store: ValidationStore::new(),
        }
    }

    pub(crate) fn no_device_cs(&self) -> bool {
        self.serialize_settings.no_device_cs
    }

    pub(crate) fn enable_row_forms(&mut self) {
        if !self.serialize_settings.validator().requires_tagging()
            && !self.serialize_settings.ascii_compatible
            && self.serialize_settings.compress_content_streams
        {
            self.row_forms.get_or_insert_with(Box::default);
        }
    }

    pub(crate) fn compact_encoding(&mut self) -> (Ref, bool) {
        if let Some(id) = self.row_forms.as_ref().and_then(|rows| rows.short_encoding) {
            return (id, false);
        }
        let id = self.new_ref();
        self.row_forms
            .as_mut()
            .expect("short codes require row forms")
            .short_encoding = Some(id);
        (id, true)
    }

    pub(crate) fn has_row_templates(&self) -> bool {
        self.row_forms
            .as_ref()
            .is_some_and(|rows| rows.stitched || rows.dictionary.is_some())
    }

    // One bounded sample per document. Keep exceptional pages inline.
    pub(crate) fn row_prefix(&mut self, bytes: &[u8]) -> Option<(Ref, bool)> {
        if let Some((sample, id)) = &self.row_forms.as_ref()?.prefix {
            return (sample.as_ref() == bytes).then_some((*id, false));
        }
        let id = self.new_ref();
        self.row_forms.as_mut()?.prefix = Some((bytes.into(), id));
        Some((id, true))
    }

    // Page content arrays concatenate in the original graphics state.
    // Each page still binds names through its own resource dictionary.
    // Compare entire command sequences between recorded operator boundaries.
    pub(crate) fn margin_stream(
        &mut self, data: &[u8], offsets: &[usize],
    ) -> Option<(usize, usize, Ref, bool)> {
        // Raw two-byte glyph IDs replace up to eight bytes of octal
        // escapes. Keep repeated text margins eligible with the compact
        // writer, without splitting short labels into separate streams.
        const MIN_SHARED_MARGIN: usize = 640;
        let &start = offsets.first()?;
        let rows = self.row_forms.as_mut()?;
        for &end in offsets.iter().rev() {
            if end < start + MIN_SHARED_MARGIN || end >= data.len() || end - start > 16384 {
                continue;
            }
            let bytes = &data[start..end];
            if let Some(id) = rows.margin_id {
                if bytes == rows.margin_sample {
                    rows.missed_margin = false;
                    return Some((start, end, id, false));
                }
            } else if rows.margin_sample.starts_with(bytes) {
                rows.margin_sample.truncate(bytes.len());
                let id = self.new_ref();
                self.row_forms.as_mut()?.margin_id = Some(id);
                return Some((start, end, id, true));
            }
        }
        // A change of font resources can rename the operands of an
        // otherwise stable prefix. Tolerate an isolated exceptional page,
        // then relearn the candidate. Earlier pages keep their original
        // references and the next match always creates a fresh object.
        if rows.margin_id.is_some() && !rows.missed_margin {
            rows.missed_margin = true;
            return None;
        }
        let &end = offsets.last()?;
        if end >= start + MIN_SHARED_MARGIN && end <= data.len() && end - start <= 16384 {
            rows.margin_id = None;
            rows.missed_margin = false;
            rows.margin_sample.clear();
            rows.margin_sample.extend_from_slice(&data[start..end]);
        }
        None
    }

    // Contents arrays concatenate in a single graphics state. Intern
    // only exact byte slices separated by complete text operators.
    pub(crate) fn margin_plan(
        &mut self, data: &[u8], offsets: &[usize], cuts: &[usize],
    ) -> Option<MarginPlan> {
        let (start, end, id, fresh) = self.margin_stream(data, offsets)?;
        let mut plan = MarginPlan { start, refs: Vec::new(), pending: Vec::new() };
        plan.add(id, fresh, start..end);
        // Keep both the slice count and the bytes held by the document
        // bounded. Cuts always belong to the last margin box.
        if cuts.is_empty() || cuts[0] <= end || data.len() - end > 1024
            || self.row_forms.as_ref()?.counter_parts.len() + cuts.len() + 1 > 64
        {
            plan.add(self.new_ref(), true, end..data.len());
            return Some(plan);
        }
        let mut from = end;
        for to in cuts.iter().copied().chain([data.len()]) {
            let bytes = &data[from..to];
            let old = self.row_forms.as_ref()?.counter_parts.get(bytes).copied();
            let id = old.unwrap_or_else(|| {
                let id = self.new_ref();
                self.row_forms.as_mut().unwrap().counter_parts.insert(bytes.into(), id);
                id
            });
            plan.add(id, old.is_none(), from..to);
            from = to;
        }
        Some(plan)
    }

    // Plain repeated rows reference one document-wide form dictionary.
    // Resource names are local to the page, so match the ordered font
    // references too. Complex pages keep their own resource dictionary.
    pub(crate) fn row_resources(&mut self, rd: &resource::ResourceDictionary) -> Option<Ref> {
        let (forms, fonts) = rd.row_template()?;
        let entries = &self.row_forms.as_ref()?.resources;
        if let Some((_, _, id)) = entries
            .iter()
            .find(|(x, f, _)| *x == forms && f.as_ref() == fonts)
        {
            return Some(*id);
        }
        if entries.len() >= 8 {
            return None;
        }
        let id = self.new_ref();
        self.row_forms
            .as_mut()?
            .resources
            .push((forms, fonts.into(), id));
        let mut chunk = Chunk::with_capacity(256);
        rd.write_dictionary(
            &mut chunk.indirect(id).start(),
            self.serialize_settings.pdf_version(),
        );
        self.chunk_container
            .x_objects
            .push(Deferred::new(move || chunk));
        Some(id)
    }

    pub(crate) fn heading_form(
        &mut self, x: f32, setup: &[u8], glyphs: &[u8], fonts: &[Ref],
    ) -> Option<(Ref, resource::RowForm)> {
        // The print adapter enables row forms only on untagged documents.
        let rows = self.row_forms.as_mut()?;
        let Some(old) = rows.heading.as_deref().filter(|h| {
            h.x == x && h.setup.as_ref() == setup && h.glyphs.as_ref() == glyphs
                && h.fonts.as_ref() == fonts
        }) else {
            // A one-off opening strip must not prevent a later heading
            // from being learned. Keep a form once it has been reused.
            if rows.heading.as_ref().is_none_or(|h| h.form.is_none()) {
                rows.heading = Some(Box::new(Heading {
                    x, setup: setup.into(), glyphs: glyphs.into(), fonts: fonts.into(), form: None,
                }));
            }
            return None;
        };
        if let Some(form) = old.form {
            return Some((rows.dictionary?, form));
        }
        // Only build the stream on the second occurrence. Further hits
        // compare borrowed slices of the writer with no new allocations.
        let mut inner = pdf_writer::Content::with_capacity(setup.len() + glyphs.len() + 96);
        inner.op("cm").operand(crate::content::Decimal("0.23999999 0 0 0.23999999 0 0"));
        inner.transform([3.125, 0., 0., 3.125, x * 3.125, 0.]);
        let mut bytes = inner.finish().into_vec();
        bytes.push(b'\n');
        bytes.extend_from_slice(setup);
        bytes.extend_from_slice(glyphs);
        bytes.extend_from_slice(b"\nET");
        // The baseline lies inside a sheet of at most 2048pt per axis.
        // Include the complete visible sheet on both sides of the origin.
        let bbox = pdf_writer::Rect::new(-2050., -2050., 2050., 2050.);
        let result = self.add_row_form(bytes, bbox, fonts.into())?;
        self.row_forms.as_mut()?.heading.as_mut()?.form = Some(result.1);
        Some(result)
    }

    pub(crate) fn row_form(
        &mut self, ops: &[crate::content::RectOp], paint: impl FnOnce(&mut pdf_writer::Content),
    ) -> Option<(Ref, resource::RowForm)> {
        let rows = self.row_forms.as_mut()?;
        match rows.bands.get_mut(ops) {
            Some((_, Some(form))) => return Some((rows.dictionary?, *form)),
            Some((hits, None)) if *hits < 2 => {
                *hits += 1;
                return None;
            }
            None => {
                if rows.bands.len() < 256 {
                    rows.bands.insert(ops.into(), (1, None));
                }
                return None;
            }
            _ => {}
        }
        let mut content = pdf_writer::Content::with_capacity(ops.len() * 56);
        paint(&mut content);
        let buf = content.finish();
        self.register_limits(buf.limits());
        // Keep the original scale on the page. Give the BBox a guard
        // around all painted edges so it cannot clip edge antialiasing.
        let mut bbox = [i16::MAX, i16::MAX, i16::MIN, i16::MIN];
        for op in ops {
            let [x, y, u, v] = crate::content::rect_edges(op);
            bbox = [bbox[0].min(x), bbox[1].min(y), bbox[2].max(u), bbox[3].max(v)];
        }
        let [x, y, u, v] = bbox.map(f32::from);
        let bbox = pdf_writer::Rect::new(x - 4., y - 4., u + 4., v + 4.);
        let result = self.add_row_form(buf.into_vec(), bbox, Box::default())?;
        self.row_forms.as_mut()?.bands.get_mut(ops)?.1 = Some(result.1);
        Some(result)
    }

    pub(crate) fn add_row_form(
        &mut self, data: Vec<u8>, bbox: pdf_writer::Rect, fonts: Box<[Ref]>,
    ) -> Option<(Ref, resource::RowForm)> {
        let index = u8::try_from(self.row_forms.as_ref()?.ids.len()).ok()?;
        let id = self.new_ref();
        let dict = match self.row_forms.as_ref()?.dictionary {
            Some(id) => id,
            None => self.new_ref(),
        };
        let rows = self.row_forms.as_mut()?;
        let form = resource::RowForm { index, object: id };
        rows.dictionary = Some(dict);
        rows.ids.push(id);
        if let Some(recorded) = &mut self.recorded {
            recorded.rows.push(id);
            let sheet = Sheet::with_fonts(data, fonts.into_vec());
            let bbox = [bbox.x1, bbox.y1, bbox.x2, bbox.y2];
            self.record(id, Piece::Form(crate::replay::Form { sheet, bbox, group: false, isolated: false }));
        } else {
            rows.pending.push(PendingRow { id, bbox, data, fonts });
        }
        Some((dict, form))
    }

    fn finish_row_forms(&mut self) {
        let Some(rows) = self.row_forms.take() else { return };
        let Some(id) = rows.dictionary else { return };
        let mut chunk = Chunk::new();
        for pending in rows.pending {
            pending.write(&mut chunk);
        }
        let mut dict = chunk.indirect(id).dict();
        for (index, &object) in rows.ids.iter().enumerate() {
            dict.pair(Name(&resource::row_name(index as u8)), object);
        }
        dict.finish();
        self.chunk_container.x_objects.push(Deferred::new(move || chunk));
    }

    pub(crate) fn page_infos(&self) -> &[PageInfo] {
        &self.page_infos
    }

    pub(crate) fn page_infos_mut(&mut self) -> &mut [PageInfo] {
        &mut self.page_infos
    }

    pub(crate) fn set_outline(&mut self, outline: Outline) {
        // Only set it if it's not empty or if the current validator requires an
        // outline.
        if !outline.is_empty()
            || self
                .serialize_settings
                .validator()
                .prohibits(&ValidationError::MissingDocumentOutline)
        {
            self.global_objects.outline = MaybeTaken::new(Some(outline));
        }
    }

    pub(crate) fn set_location(&mut self, location: Location) {
        self.location = Some(location)
    }

    pub(crate) fn reset_location(&mut self) {
        self.location = None
    }

    pub(crate) fn set_metadata(&mut self, metadata: Metadata) {
        self.chunk_container.metadata = Some(metadata);
    }

    pub(crate) fn embed_file(&mut self, file: EmbeddedFile) -> Option<()> {
        let name = file.path.clone();
        let ref_ = self.register_cacheable(file);
        if self
            .global_objects
            .embedded_files
            .insert(name, ref_)
            .is_some()
        {
            None
        } else {
            Some(())
        }
    }

    pub(crate) fn set_tag_tree(&mut self, root: TagTree) {
        // Only set the tag tree if the user actually enabled tagging.
        if self.serialize_settings.enable_tagging {
            self.global_objects.tag_tree = MaybeTaken::new(Some(root))
        }
    }

    pub(crate) fn new_ref(&mut self) -> Ref {
        self.cur_ref.bump()
    }

    pub(crate) fn serialize_settings(&self) -> Arc<SerializeSettings> {
        self.serialize_settings.clone()
    }

    #[cfg(feature = "pdf")]
    pub(crate) fn embed_pdf_pages(&mut self, pdf: &PdfDocument, page_indices: &[usize]) {
        for page_idx in page_indices {
            let page_ref = self.new_ref();
            let size = pdf
                .pages()
                .get(*page_idx)
                .and_then(|p| {
                    let (x, y) = p.render_dimensions();
                    Size::from_wh(x, y)
                })
                // In case the page doesn't exist, we will catch the error later, so just use
                // a dummy size.
                .unwrap_or(Size::from_wh(1.0, 1.0).unwrap());
            self.global_objects
                .pdf_ctx
                .add_page(pdf, *page_idx, page_ref, self.location);
            self.page_infos.push(PageInfo::Pdf {
                ref_: page_ref,
                size,
            });
        }
    }

    #[cfg(feature = "pdf")]
    pub(crate) fn embed_pdf_page_as_xobject(&mut self, pdf: &PdfDocument, page_idx: usize) -> Ref {
        let xobj_ref = self.new_ref();

        // Note that `add_xobject` might return a different ref than the one we created.
        self.global_objects
            .pdf_ctx
            .add_xobject(pdf, page_idx, xobj_ref, self.location)
    }

    pub(crate) fn page_tree_ref(&mut self) -> Ref {
        self.page_tree_ref
    }

    pub(crate) fn register_font_container(&mut self, font: Font) -> Rc<RefCell<FontContainer>> {
        self.global_objects
            .font_map
            .entry(font.clone())
            .or_insert_with(|| Rc::new(RefCell::new(FontContainer::new(font.clone()))))
            .clone()
    }

    /// Hand the shapes of every used font to the recorded pages.
    pub(crate) fn record_fonts(&mut self) {
        for container in self.global_objects.font_map.take().into_values() {
            let container = container.borrow();
            for font in container.type3_mapper().fonts() {
                let id = self.register_font_identifier(font.identifier()).get_ref();
                let face = font.record(self);
                self.record(id, Piece::Face(face));
            }
            let cid = container.cid_font();
            if cid.is_empty() {
                continue;
            }
            let id = self.register_font_identifier(cid.identifier()).get_ref();
            for (alias, face) in cid.record() {
                self.record(alias.unwrap_or(id), Piece::Face(face));
            }
        }
    }

    pub(crate) fn record(&mut self, id: Ref, piece: Piece) {
        if let Some(recorded) = &mut self.recorded {
            recorded.pieces.push((id, piece));
        }
    }

    pub(crate) fn validation_store(&mut self) -> &mut ValidationStore {
        &mut self.validation_store
    }

    pub(crate) fn finish(mut self, sink: Option<&mut dyn std::io::Write>) -> KrillaResult<Pdf> {
        // We need to be careful here that we serialize the objects in the right order,
        // as in some cases we use MaybeTake::take to remove an object, which means that
        // no object that is serialized afterwards must depend on it.

        // Serialize all objects that can only be written in the end.
        self.serialize_destination_profiles();
        self.serialize_page_label_tree();
        self.serialize_outline()?;
        self.serialize_fonts()?;
        self.serialize_pages()?;
        self.serialize_page_tree();
        #[cfg(feature = "pdf")]
        self.serialize_embedded_pdfs()?;
        self.serialize_xyz_destinations()?;
        // It is important that we serialize the tags AFTER we have serialized the pages,
        // because page serialization will update the annotation refs of the page infos,
        // and when serializing the parent tree map we need to know the refs of the annotations
        self.serialize_tag_tree()?;

        #[cfg(feature = "raster-images")]
        self.flush_gradient_sheets();
        self.finish_row_forms();
        // Create the final PDF.
        let pdf = {
            let chunk_container = std::mem::take(&mut self.chunk_container);
            chunk_container.finish(&mut self, sink)?
        };
        self.register_limits(pdf.limits());

        self.check_limits();

        if !self.validation_errors.is_empty() {
            // Deduplicate errors, while still preserving order.
            let mut errors = vec![];
            let mut seen = HashSet::new();

            for error in self.validation_errors {
                if !seen.contains(&error) {
                    seen.insert(error.clone());
                    errors.push(error);
                }
            }

            return Err(KrillaError::Validation(errors));
        }

        // Just a sanity check that we've actually processed all items.
        self.global_objects.assert_all_taken();

        Ok(pdf)
    }
}

/// Various registration methods.
impl SerializeContext {
    pub(crate) fn register_validation_error(&mut self, error: ValidationError) {
        if self.serialize_settings.validator().prohibits(&error) {
            self.validation_errors.push(error);
        }
    }

    pub(crate) fn register_limits(&mut self, limits: &Limits) {
        self.limits.merge(limits);
    }

    pub(crate) fn register_page_struct_parent(
        &mut self,
        page_index: usize,
        num_mcids: i32,
    ) -> Option<i32> {
        if self.serialize_settings.enable_tagging {
            if num_mcids == 0 {
                return None;
            }

            let id = self.global_objects.struct_parents.len();
            self.global_objects
                .struct_parents
                .push(StructParentElement::Page(page_index, num_mcids));
            Some(i32::try_from(id).unwrap())
        } else {
            None
        }
    }

    /// Register the struct parent integer in the parent tree.
    /// The annotation parent must be later set using [`Self::set_annotation_parent`].
    pub(crate) fn register_annotation_parent(&mut self, ai: AnnotationIdentifier) -> Option<i32> {
        if self.serialize_settings.enable_tagging {
            let id = self.global_objects.struct_parents.len();
            self.global_objects
                .struct_parents
                .push(StructParentElement::Annotation(ai));
            Some(i32::try_from(id).unwrap())
        } else {
            None
        }
    }

    pub(crate) fn register_named_destination(&mut self, nd: NamedDestination) {
        let dest_ref = self.register_xyz_destination((*nd.xyz_dest).clone());
        self.global_objects.named_destinations.insert(nd, dest_ref);
    }

    pub(crate) fn publish_ready(&mut self, sink: &mut dyn std::io::Write) -> std::io::Result<()> {
        self.chunk_container.publish(
            &self.serialize_settings,
            self.compressor.as_mut(),
            &mut self.global_objects.pending_pages,
            sink,
        )
    }

    pub(crate) fn register_page(&mut self, page: InternalPage) {
        #[cfg(feature = "raster-images")]
        self.flush_gradient_sheets();
        let ref_ = self.new_ref();
        self.page_infos.push(PageInfo::Krilla {
            ref_,
            surface_size: page.page_settings.surface_size(),
            // Will be populated when the page is serialized.
            annotations: vec![],
        });
        self.global_objects.labels.push(page.page_settings.page_label().clone());
        // Ordinary pages need no future refs. Keep the original slot for pages
        // with annotations so their destination refs can be resolved at finish.
        let ready = if page.annotations.is_empty() {
            Some(page.serialize_plain(self, ref_))
        } else {
            self.global_objects.pending_pages.push((self.chunk_container.pages.len(), ref_, page));
            None
        };
        // A rendezvous hands off the next job only after the previous job
        // has finished. Leave unresolved annotations in their original slots.
        if self.chunk_container.progressive.is_none() {
            if let (Some(lane), Some(Some(previous))) =
                (self.compressor.as_mut(), self.chunk_container.pages.last_mut())
            {
                previous.pack(lane);
            }
        }
        self.chunk_container.pages.push(ready);
    }

    fn register_cached<T: SipHashable>(
        &mut self,
        item: T,
        mut func: impl FnMut(&mut Self, T, Ref),
    ) -> Ref {
        let hash = item.sip_hash();
        if let Some(_ref) = self.cached_mappings.get(&hash) {
            *_ref
        } else {
            let root_ref = self.new_ref();
            func(self, item, root_ref);
            self.cached_mappings.insert(hash, root_ref);
            root_ref
        }
    }

    pub(crate) fn register_cacheable<T>(&mut self, object: T) -> Ref
    where
        T: Cacheable,
    {
        self.register_cached(object, |sc, object, root_ref| {
            if sc.recorded.is_some() {
                if let Some(piece) = object.piece(sc) {
                    sc.record(root_ref, piece);
                }
                return;
            }
            let chunk_container_fn = object.chunk_container();
            let chunk = object.serialize(sc, root_ref);
            chunk_container_fn(&mut sc.chunk_container).push(chunk);
        })
    }

    pub(crate) fn register_resourceable<T>(&mut self, object: T) -> T::Resource
    where
        T: Resourceable,
    {
        Resource::new(self.register_cacheable(object))
    }

    #[cfg(feature = "raster-images")]
    pub(crate) fn flush_gradient_sheets(&mut self) {
        for sheet in std::mem::take(&mut self.gradient_sheets) {
            let id = sheet.id;
            if self.recorded.is_some() {
                self.record(id, Piece::Image(sheet.image()));
                continue;
            }
            let chunk = sheet.image().serialize_gradient(self, id);
            self.chunk_container.images.push(chunk);
        }
    }

    #[cfg(feature = "raster-images")]
    pub(crate) fn gradient_mask(&mut self, size: (u32, u32), bytes: &[u8]) -> (Ref, bool) {
        // Only generated, non-interpolated 8-bit DeviceGray masks reach here.
        let key = ("gradient-mask", size, bytes.sip_hash()).sip_hash();
        if let Some(&id) = self.cached_mappings.get(&key) {
            return (id, false);
        }
        let id = self.new_ref();
        self.cached_mappings.insert(key, id);
        (id, true)
    }

    #[cfg(feature = "raster-images")]
    pub(crate) fn register_band(&mut self, band: crate::graphics::image::GradientBand) -> Ref {
        let key = band.key();
        if let Some(id) = self.cached_mappings.get(&key) {
            return *id;
        }
        // Bound the scan even for adversarial overlapping or mixed-width paints.
        let id = if let Some(s) = self
            .gradient_sheets
            .iter_mut()
            .rev()
            .find_map(|s| s.append(&band).then_some(s.id))
        {
            s
        } else {
            if self.gradient_sheets.len() == 8 {
                self.flush_gradient_sheets();
            }
            let id = self.new_ref();
            self.gradient_sheets
                .push(crate::graphics::image::Sheet::new(id, band));
            id
        };
        self.cached_mappings.insert(key, id);
        id
    }

    #[cfg(feature = "raster-images")]
    pub(crate) fn register_image(&mut self, image: Image) -> Ref {
        self.register_cached(image, |sc, object, root_ref| {
            if sc.recorded.is_some() {
                return sc.record(root_ref, Piece::Image(object));
            }
            let chunk = object.serialize(sc, root_ref);
            sc.chunk_container.images.push(chunk);
        })
    }

    pub(crate) fn register_xyz_destination(&mut self, dest: XyzDestination) -> Ref {
        self.register_cached(dest, |sc, object, root_ref| {
            sc.global_objects.xyz_destinations.push((root_ref, object));
        })
    }

    pub(crate) fn register_page_label(&mut self, page_label: PageLabel) -> Ref {
        let ref_ = self.new_ref();
        let chunk = page_label.serialize(ref_);
        self.chunk_container.page_labels.push(chunk);
        ref_
    }

    pub(crate) fn register_font_identifier(&mut self, f: FontIdentifier) -> resource::Font {
        let hash = f.sip_hash();
        if let Some(_ref) = self.cached_mappings.get(&hash) {
            resource::Font::new(*_ref)
        } else {
            let root_ref = self.new_ref();
            self.cached_mappings.insert(hash, root_ref);
            resource::Font::new(root_ref)
        }
    }

    pub(crate) fn register_colorspace(&mut self, cs: ColorSpace) -> MaybeDeviceColorSpace {
        match cs {
            ColorSpace::CieBased(CieBasedColorSpace::Srgb) => {
                MaybeDeviceColorSpace::ColorSpace(self.register_resourceable(ICCBasedColorSpace(
                    self.serialize_settings.pdf_version().rgb_icc(),
                )))
            }
            ColorSpace::CieBased(CieBasedColorSpace::Luma) => {
                MaybeDeviceColorSpace::ColorSpace(self.register_resourceable(ICCBasedColorSpace(
                    self.serialize_settings.pdf_version().grey_icc(),
                )))
            }
            ColorSpace::CieBased(CieBasedColorSpace::Cmyk(cs)) => {
                MaybeDeviceColorSpace::ColorSpace(self.register_resourceable(cs))
            }
            ColorSpace::Device(DeviceColorSpace::Gray) => MaybeDeviceColorSpace::DeviceGray,
            ColorSpace::Device(DeviceColorSpace::Rgb) => MaybeDeviceColorSpace::DeviceRgb,
            ColorSpace::Device(DeviceColorSpace::Cmyk) => MaybeDeviceColorSpace::DeviceCMYK,
            ColorSpace::Special(SpecialColorSpace::Separation(s)) => {
                MaybeDeviceColorSpace::ColorSpace(
                    self.register_resourceable(SeparationColorSpace::new(s)),
                )
            }
        }
    }
}

/// Various serialization methods.
/// All methods are supposed to only be called once in `SerializeContext::finish`!
impl SerializeContext {
    fn serialize_destination_profiles(&mut self) {
        let validator = self.serialize_settings.validator();
        self.chunk_container.destination_profiles = validator.output_intent().map(|subtype| {
            let root_ref = self.new_ref();
            let mut chunk = Chunk::new();

            let oi_ref = self.new_ref();
            let mut oi = chunk.indirect(oi_ref).start::<OutputIntent>();
            let icc_profile = self.serialize_settings.pdf_version().rgb_icc();

            oi.dest_output_profile(self.register_cacheable(icc_profile.clone()))
                .subtype(subtype)
                .output_condition_identifier(TextStr("Custom"))
                .output_condition(TextStr("sRGB"))
                .registry_name(TextStr(""))
                .info(TextStr(
                    format!(
                        "sRGB v{}.{}",
                        icc_profile.metadata().major,
                        icc_profile.metadata().minor
                    )
                    .as_str(),
                ));
            oi.finish();

            let mut array = chunk.indirect(root_ref).array();
            array.item(oi_ref);
            array.finish();

            (root_ref, chunk)
        });
    }

    fn serialize_page_label_tree(&mut self) {
        let labels = std::mem::take(&mut self.global_objects.labels);
        if let Some(container) = PageLabelContainer::new(&labels) {
            let page_label_tree_ref = self.new_ref();
            let chunk = container.serialize(self, page_label_tree_ref);
            self.chunk_container.page_label_tree = Some((page_label_tree_ref, chunk));
        }
    }

    fn serialize_outline(&mut self) -> KrillaResult<()> {
        let outline = self.global_objects.outline.take();
        if let Some(outline) = &outline {
            let outline_ref = self.new_ref();
            let chunk = outline.serialize(self, outline_ref)?;
            self.chunk_container.outline = Some((outline_ref, chunk));
        } else {
            self.register_validation_error(ValidationError::MissingDocumentOutline);
        }

        Ok(())
    }

    #[cfg(feature = "pdf")]
    fn serialize_embedded_pdfs(&mut self) -> KrillaResult<()> {
        let pdf_ctx = self.global_objects.pdf_ctx.take();

        pdf_ctx.serialize(self)
    }

    fn serialize_fonts(&mut self) -> KrillaResult<()> {
        let fonts = self.global_objects.font_map.take();
        for font_container in fonts.values() {
            let borrowed = font_container.borrow();

            if !borrowed.type3_mapper().is_empty() {
                // Never reuse a glyph reference across documents or faces.
                let mut programs = Default::default();
                for t3_font in borrowed.type3_mapper().fonts() {
                    let f = self.register_font_identifier(t3_font.identifier());
                    let chunk = t3_font.serialize(self, f.get_ref(), &mut programs);
                    self.chunk_container.fonts.push(chunk);
                }
            }

            if !borrowed.cid_font().is_empty() {
                let f = self.register_font_identifier(borrowed.cid_font().identifier());
                let chunk = borrowed.cid_font().serialize(self, f.get_ref())?;
                self.chunk_container.fonts.push(chunk);
            }
        }

        Ok(())
    }

    fn serialize_pages(&mut self) -> KrillaResult<()> {
        for (slot, ref_, page) in self.global_objects.pending_pages.take() {
            self.chunk_container.pages[slot] = Some(page.serialize(self, ref_)?);
        }

        Ok(())
    }

    fn serialize_page_tree(&mut self) {
        let mut page_tree_chunk = Chunk::new();
        page_tree_chunk
            .pages(self.page_tree_ref)
            .count(self.page_infos.len() as i32)
            .kids(self.page_infos.iter().map(|i| i.ref_()));
        self.chunk_container.page_tree = Some((self.page_tree_ref, page_tree_chunk));
    }

    fn serialize_xyz_destinations(&mut self) -> KrillaResult<()> {
        let xyz_destinations = self.global_objects.xyz_destinations.take();
        for (ref_, dest) in &xyz_destinations {
            let chunk = dest.serialize(self, *ref_)?;
            self.chunk_container.destinations.push(chunk);
        }

        Ok(())
    }

    fn serialize_tag_tree(&mut self) -> KrillaResult<()> {
        let tag_tree = self.global_objects.tag_tree.take();
        let struct_parents = self.global_objects.struct_parents.take();
        if let Some(root) = &tag_tree {
            let mut parent_tree_map = HashMap::new();
            let mut id_tree_map = BTreeMap::new();
            let struct_tree_root_ref = self.new_ref();
            let (document_ref, struct_elems) = root.serialize(
                self,
                &mut parent_tree_map,
                &mut id_tree_map,
                struct_tree_root_ref,
            )?;
            self.chunk_container.struct_elements = struct_elems;

            root.validate(&id_tree_map)?;

            let mut chunk = Chunk::new();
            let mut tree = chunk
                .indirect(struct_tree_root_ref)
                .start::<StructTreeRoot>();

            let mut sub_chunks = vec![];

            if self.serialize_settings.pdf_version() < PdfVersion::Pdf20 {
                let mut role_map = tree.role_map();
                // Custom structure elements.
                role_map.insert(Name(b"Datetime"), StructRole::Span);
                role_map.insert(Name(b"Terms"), StructRole::Part);

                // PDF 2.0 exclusive structure elements.
                role_map.insert(Name(b"Title"), StructRole::P);
                role_map.insert(Name(b"Strong"), StructRole::Span);
                role_map.insert(Name(b"Em"), StructRole::Span);
                for level in self.global_objects.custom_heading_roles.iter() {
                    let role2 = StructRole2::Heading(*level);
                    role_map.insert(role2.to_name(&mut [0; 6]), StructRole::P);
                }
            } else {
                let mut namespaces = tree.namespaces();

                // PDF 2.0 standard structure namespace
                namespaces.item(self.pdf2_ns.ssn_ref);
                let mut ns_chunk = Chunk::new();
                ns_chunk.namespace(self.pdf2_ns.ssn_ref).pdf_2_ns();
                sub_chunks.push(ns_chunk);

                // Custom krilla namspace
                namespaces.item(self.pdf2_ns.krilla_ref);
                let mut ns_chunk = Chunk::new();
                let mut ns = ns_chunk.namespace(self.pdf2_ns.krilla_ref);
                ns.ns(TextStr("https://github.com/LaurenzV/krilla"));

                // Custom structure elements.
                ns.role_map_ns()
                    .to_pdf_2_0(Name(b"Datetime"), StructRole2::Span, self.pdf2_ns.ssn_ref)
                    .to_pdf_2_0(Name(b"Terms"), StructRole2::Part, self.pdf2_ns.ssn_ref);

                ns.finish();
                sub_chunks.push(ns_chunk);
            }
            tree.children().item(document_ref);

            if !struct_parents.is_empty() {
                let mut parent_tree = tree.parent_tree();
                let mut tree_nums = parent_tree.nums();

                for (index, struct_parent) in struct_parents.iter().enumerate() {
                    match *struct_parent {
                        StructParentElement::Page(page_index, num_mcids) => {
                            let mut list_chunk = Chunk::new();
                            let list_ref = self.new_ref();

                            let mut refs = list_chunk.indirect(list_ref).array();

                            for mcid in 0..num_mcids {
                                let rci = PageTagIdentifier::new(page_index, mcid);
                                refs.item(parent_tree_map.get(&rci.into()).unwrap_or_else(|| {
                                    panic!(
                                        "page tag identifier {rci:?} doesn't appear in the tag tree"
                                    )
                                }));
                            }

                            refs.finish();

                            sub_chunks.push(list_chunk);
                            tree_nums.insert(index as i32, list_ref);
                        }
                        StructParentElement::Annotation(ai) => {
                            // Write a reference to the parent structure element.
                            // From the PDF 1.7 spec (14.7.5.4 Finding structure elements from content items):
                            // > For an object identified as a content item by means of an object reference
                            // > (see 14.7.5.3, "PDF objects as content items"), the value shall be an
                            // > indirect reference to the parent structure element.
                            let page_annotations = &self.page_infos[ai.page_index].annotations();
                            let parent_ref =
                                *page_annotations[ai.annot_index].1.get().unwrap_or_else(|| {
                                    panic!("annotation identifier {ai:?} doesn't appear in the tag tree")
                                });
                            tree_nums.insert(index as i32, parent_ref);
                        }
                    }
                }

                tree_nums.finish();
                parent_tree.finish();
            }

            if !id_tree_map.is_empty() {
                let mut id_tree = tree.id_tree();
                let mut names = id_tree.names();

                for (name, ref_) in id_tree_map {
                    names.insert(Str(name.as_bytes()), ref_);
                }
            }

            if !struct_parents.is_empty() {
                tree.parent_tree_next_key(struct_parents.len() as i32);
            }
            tree.finish();

            for sub_chunk in sub_chunks {
                chunk.extend(&sub_chunk);
            }

            self.chunk_container.struct_tree_root = Some((struct_tree_root_ref, chunk));
        } else {
            self.register_validation_error(ValidationError::MissingTagging);
        }

        Ok(())
    }

    fn check_limits(&mut self) {
        const STR_LEN: usize = 32767;
        const NAME_LEN: usize = 127;

        // These only apply to PDF 1.4 and PDF/A-1.
        const MAX_FLOAT: f32 = 32767.0;
        const DICT_LEN: usize = 4095;
        const ARRAY_LEN: usize = 8191;

        if self.cur_ref > Ref::new(8388607) {
            self.register_validation_error(ValidationError::TooManyIndirectObjects)
        }

        if self.limits.str_len() > STR_LEN {
            self.register_validation_error(ValidationError::TooLongString);
        }

        if self.limits.name_len() > NAME_LEN {
            self.register_validation_error(ValidationError::TooLongName);
        }

        if self.limits.real() > MAX_FLOAT {
            self.register_validation_error(ValidationError::TooLargeFloat);
        }

        if self.limits.array_len() > ARRAY_LEN {
            self.register_validation_error(ValidationError::TooLongArray);
        }

        if self.limits.dict_entries() > DICT_LEN {
            self.register_validation_error(ValidationError::TooLongDictionary);
        }
    }
}

/// This struct is essentially a thin wrapper around `std::mem::replace`. When finishing the
/// document, we need to take ownership of many of the items in `GlobalObjects` in order to
/// prevent having to clone them. However, the problem is that we cannot easily take ownership
/// of them, because they are part of the SerializeContext. Because of this, what we
/// do is that we `std::mem::replace` the elements step by step and then serialize them.
/// The `MaybeTaken` struct helps us to ensure that once we have taken a value, we do not
/// accidentally attempt to write/read it again.
pub(crate) struct MaybeTaken<T>(Option<T>);

impl<T> MaybeTaken<T> {
    pub(crate) fn new(item: T) -> Self {
        Self(Some(item))
    }

    pub(crate) fn is_taken(&self) -> bool {
        self.0.is_none()
    }
}

impl<T> MaybeTaken<T> {
    #[track_caller]
    pub(crate) fn take(&mut self) -> T {
        self.0.take().expect("value was already taken before")
    }
}

impl<T: Default> Default for MaybeTaken<T> {
    fn default() -> Self {
        Self::new(T::default())
    }
}

impl<T> Deref for MaybeTaken<T> {
    type Target = T;

    #[track_caller]
    fn deref(&self) -> &Self::Target {
        self.0.as_ref().expect("value was taken")
    }
}

impl<T> DerefMut for MaybeTaken<T> {
    #[track_caller]
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.0.as_mut().expect("value was taken")
    }
}

pub(crate) struct Pdf2Namespaces {
    /// The ref of the PDF 2.0 standard structure namspace (`https://www.iso.org/pdf2/ssn`).
    pub(crate) ssn_ref: Ref,
    /// The ref of the custom krilla namespace used for role mapping.
    pub(crate) krilla_ref: Ref,
}

#[derive(Default)]
pub(crate) struct GlobalObjects {
    /// All named destinations that have been registered, including a Ref to their destination.
    // Needs to be pub(crate) because writing of named destinations happens in `ChunkContainer`.
    pub(crate) named_destinations: MaybeTaken<HashMap<NamedDestination, Ref>>,
    /// A map from fonts to font container.
    font_map: MaybeTaken<IndexMap<Font, Rc<RefCell<FontContainer>>>>,
    /// All XYZ destinations used in the document. The reason we need to store them
    /// separately is that we can only serialize them in the very end, once all pages
    /// have been written, so that we know the Ref of the page they belong to.
    xyz_destinations: MaybeTaken<Vec<(Ref, XyzDestination)>>,
    labels: Vec<PageLabel>,
    /// Only annotated pages can depend on later pages.
    pending_pages: MaybeTaken<Vec<(usize, Ref, InternalPage)>>,
    /// Stores the struct parent elements.
    struct_parents: MaybeTaken<Vec<StructParentElement>>,
    /// Stores the document outline.
    outline: MaybeTaken<Option<Outline>>,
    /// Stores the tag tree.
    tag_tree: MaybeTaken<Option<TagTree>>,
    /// Stores the association of the names of embedded files to their refs,
    /// for the catalog dictionary.
    pub(crate) embedded_files: MaybeTaken<BTreeMap<String, Ref>>,
    /// A list of custom headings numbers used in the document.
    pub(crate) custom_heading_roles: BTreeSet<NonZeroU16>,
    /// The context tracking all of the pdfs and their pages that have been inserted.
    #[cfg(feature = "pdf")]
    pub(crate) pdf_ctx: MaybeTaken<PdfSerializerContext>,
}

impl GlobalObjects {
    pub(crate) fn assert_all_taken(&self) {
        assert!(self.named_destinations.is_taken());
        assert!(self.font_map.is_taken());
        assert!(self.xyz_destinations.is_taken());
        assert!(self.pending_pages.is_taken());
        assert!(self.struct_parents.is_taken());
        assert!(self.outline.is_taken());
        assert!(self.tag_tree.is_taken());
        assert!(self.embedded_files.is_taken());
        #[cfg(feature = "pdf")]
        assert!(self.pdf_ctx.is_taken());
    }
}

pub(crate) trait Cacheable: SipHashable {
    fn chunk_container(&self) -> ChunkContainerFn;
    fn serialize(self, sc: &mut SerializeContext, root_ref: Ref) -> Deferred<Chunk>;
    /// The same object for recorded pages, or `None` if they cannot draw it.
    fn piece(self, _: &mut SerializeContext) -> Option<Piece>
    where
        Self: Sized,
    {
        None
    }
}

#[cfg(test)]
mod heading_tests {
    use super::*;

    #[test]
    fn relearn_until_a_heading_is_confirmed() {
        let mut sc = SerializeContext::new(SerializeSettings::default());
        sc.enable_row_forms();
        let a = sc.new_ref();
        let b = sc.new_ref();
        let mut emit = |text: &[u8], font| {
            sc.heading_form(16., b"BT\n", text, &[font])
        };
        assert!(emit(b"(Opening) Tj", a).is_none());
        assert!(emit(b"(Item) Tj", a).is_none());
        // Identical operators can refer to a different subset.
        assert!(emit(b"(Item) Tj", b).is_none());
        let confirmed = emit(b"(Item) Tj", b).unwrap();
        assert!(emit(b"(Item) Tj", a).is_none());
        assert!(emit(b"(Other) Tj", b).is_none());
        assert_eq!(emit(b"(Item) Tj", b), Some(confirmed));
    }
}
