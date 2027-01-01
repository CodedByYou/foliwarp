//! Working with pages of a PDF document.

use std::cell::OnceCell;
use std::num::NonZeroU32;
use std::ops::DerefMut;

use pdf_writer::types::TabOrder;
use pdf_writer::writers::NumberTree;
use pdf_writer::{Chunk, Finish, Ref, TextStr};

use crate::configure::PdfVersion;
use crate::content::ContentBuilder;
use crate::error::KrillaResult;
use crate::geom::{Rect, Size, Transform};
use crate::interactive::annotation::Annotation;
use crate::interchange::tagging::{Identifier, PageTagIdentifier};
use crate::replay::Sheet;
use crate::resource::ResourceDictionary;
use crate::serialize::{PageInfo, SerializeContext};
use crate::stream::{FilterStreamBuilder, PageScratch, Stream};
use crate::surface::Surface;
use crate::tagging::AnnotationIdentifier;
use crate::util::Deferred;
use std::sync::{Arc, OnceLock, atomic::{AtomicUsize, Ordering}, mpsc};

// Rendezvous, not a queue. Only one detached page may be in flight, even
// when the producer outruns compression. References and resources remain
// on the rendering thread and the writer consumes chunks in page order.
type Job = Box<dyn FnOnce(&mut PageScratch) + Send>;
static ACTIVE: AtomicUsize = AtomicUsize::new(0);
pub(crate) struct Compressor {
    sender: Option<mpsc::SyncSender<Job>>,
    // Return one finished scratch allocation to the producer, never a
    // serialized page or document data shared with another renderer.
    spare: Option<Vec<u8>>,
    worker: Option<std::thread::JoinHandle<()>>,
    // Recycle one bounded stream builder within this document only.
    returned: Option<Chunk>,
}
impl Compressor {
    pub(crate) fn start() -> Option<Self> {
        if cfg!(feature = "rayon") || cfg!(target_arch = "wasm32") {
            return None;
        }
        let limit = std::thread::available_parallelism().ok()?.get() / 2;
        ACTIVE.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
            (n < limit).then_some(n + 1)
        }).ok()?;
        let (sender, receiver) = mpsc::sync_channel::<Job>(0);
        let mut lane = Self { sender: Some(sender), worker: None, returned: None, spare: None };
        lane.worker = Some(std::thread::Builder::new().name("pdf-page".into()).spawn(move || {
            let mut scratch = PageScratch::default();
            while let Ok(job) = receiver.recv() {
                job(&mut scratch);
            }
        }).ok()?);
        Some(lane)
    }
}
impl Compressor {
    pub(crate) fn recycle_stream(&mut self, stream: PageStream) {
        if let PageStream::Pending(slot) = stream {
            if let Some((chunk, storage)) = Arc::into_inner(slot).and_then(OnceLock::into_inner).flatten() {
                self.returned = (chunk.len() <= 128 * 1024).then_some(chunk);
                self.spare = storage;
            }
        }
    }
}

impl Drop for Compressor {
    fn drop(&mut self) {
        self.sender.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        ACTIVE.fetch_sub(1, Ordering::Relaxed);
    }
}

// Return the paint allocation alongside the compressed stream. The next
// rendezvous already synchronizes the worker and the producer.
type PageResult = (Chunk, Option<Vec<u8>>);
pub(crate) enum PageStream {
    Inline(Deferred<Chunk>),
    Pending(Arc<OnceLock<Option<PageResult>>>),
}
impl PageStream {
    fn new(lane: Option<&Compressor>, build: impl FnOnce(&mut PageScratch) -> PageResult + Send + Sync + 'static) -> Self {
        let Some(sender) = lane.and_then(|c| c.sender.as_ref()) else {
            return Self::Inline(Deferred::new(move || build(&mut PageScratch::default()).0));
        };
        let result = Arc::new(OnceLock::new());
        let output = result.clone();
        let job: Job = Box::new(move |scratch| {
            // Always wake the caller, including on compression failure.
            let _ = output.set(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| build(scratch))).ok());
        });
        if let Err(e) = sender.send(job) {
            (e.0)(&mut PageScratch::default());
        }
        Self::Pending(result)
    }

    pub(crate) fn wait(&self) -> &Chunk {
        match self {
            Self::Inline(chunk) => chunk.wait(),
            Self::Pending(chunk) => &chunk.wait().as_ref().expect("page compression failed").0,
        }
    }
}

#[derive(Clone, Debug)]
/// The settings of a page.
pub struct PageSettings {
    /// The media box of the page, which defines the visible area of the surface.
    media_box: Option<Rect>,
    /// The page label of the page.
    page_label: PageLabel,
    /// The size of the surface.
    surface_size: Size,
    /// The crop box of the page
    crop_box: Option<Rect>,
    /// The bleed box of the page
    bleed_box: Option<Rect>,
    /// The trim box of the page
    trim_box: Option<Rect>,
    /// The actual content boundaries
    art_box: Option<Rect>,
}

impl PageSettings {
    /// Create new page settings and define the size of the page surface.
    pub fn new(size: Size) -> Self {
        Self {
            media_box: Some(Rect::from_xywh(0.0, 0.0, size.width(), size.height()).unwrap()),
            surface_size: size,
            ..Default::default()
        }
    }

    /// Try to create new page settings with the specified width and height.
    ///
    /// Returns `None` if either the width or the height is not > 0.
    pub fn from_wh(width: f32, height: f32) -> Option<Self> {
        Some(Self::new(Size::from_wh(width, height)?))
    }

    /// Change the media box.
    ///
    /// The media box defines the visible area of the page when opening the PDF,
    /// so it can be distinct from the size of the surface, but in the majority
    /// of the cases you want them to match in size and align the media box
    /// at the origin of the coordinate system.
    ///
    /// If set to `None`, the dimensions will be chosen in such a way that all
    /// contents fit on the page.
    pub fn with_media_box(mut self, media_box: Option<Rect>) -> PageSettings {
        self.media_box = media_box;
        self
    }

    /// Change the page label.
    pub fn with_page_label(mut self, page_label: PageLabel) -> PageSettings {
        self.page_label = page_label;
        self
    }

    /// The current media box.
    pub(crate) fn media_box(&self) -> Option<Rect> {
        self.media_box
    }

    /// The current surface size.
    pub(crate) fn surface_size(&self) -> Size {
        self.surface_size
    }

    /// The current page label.
    pub(crate) fn page_label(&self) -> &PageLabel {
        &self.page_label
    }

    /// Change the crop box.
    ///
    /// The crop box defines the region to which the page contents are to be clipped
    /// when displayed or printed. Default is the media box.
    ///
    /// If `None`, no /CropBox attribute will be written to the page.
    pub fn with_crop_box(mut self, crop_box: Option<Rect>) -> PageSettings {
        self.crop_box = crop_box;
        self
    }

    /// The current crop box.
    pub(crate) fn crop_box(&self) -> Option<Rect> {
        self.crop_box
    }

    /// Change the bleed box.
    ///
    /// The bleed box defines the region to which the page contents needs to be clipped
    /// when output in a production environment. It includes any extra bleed area needed
    /// for printing.
    ///
    /// If `None`, no /BleedBox attribute will be written to the page.
    pub fn with_bleed_box(mut self, bleed_box: Option<Rect>) -> PageSettings {
        self.bleed_box = bleed_box;
        self
    }

    /// The current bleed box.
    pub(crate) fn bleed_box(&self) -> Option<Rect> {
        self.bleed_box
    }

    /// Change the trim box.
    ///
    /// The trim box defines the intended dimensions of the finished page after trimming.
    /// It may be smaller than the media box and bleed box to accommodate bleed for printing.
    ///
    /// If `None`, no /TrimBox attribute will be written to the page.
    pub fn with_trim_box(mut self, trim_box: Option<Rect>) -> PageSettings {
        self.trim_box = trim_box;
        self
    }

    /// The current trim box.
    pub(crate) fn trim_box(&self) -> Option<Rect> {
        self.trim_box
    }

    /// Change the art box.
    ///
    /// The art box defines the extent of the page's meaningful content (including
    /// potential white space) as intended by the page's creator.
    ///
    /// If `None`, no /ArtBox attribute will be written to the page.
    pub fn with_art_box(mut self, art_box: Option<Rect>) -> PageSettings {
        self.art_box = art_box;
        self
    }

    /// The current art box.
    pub(crate) fn art_box(&self) -> Option<Rect> {
        self.art_box
    }
}

impl Default for PageSettings {
    fn default() -> Self {
        // Default for A4.
        let width = 595.0;
        let height = 842.0;

        Self {
            media_box: Some(Rect::from_xywh(0.0, 0.0, width, height).unwrap()),
            surface_size: Size::from_wh(width, height).unwrap(),
            page_label: PageLabel::default(),
            crop_box: None,
            bleed_box: None,
            trim_box: None,
            art_box: None,
        }
    }
}

/// A single page.
///
/// You cannot create an instance of this type yourself. Instead, you should use the
/// [`Document::start_page`] (or a related method) to add a new page to a document. In most cases, all
/// you need to do is to call the [`Page::surface`] method, so you can start drawing on the page.
/// However, there are a few other operations you can perform, such as adding annotations
/// to a page.
///
/// [`Document::start_page`]: crate::Document::start_page
pub struct Page<'a> {
    sc: &'a mut SerializeContext,
    page_settings: PageSettings,
    page_index: usize,
    page_stream: Stream,
    num_mcids: i32,
    annotations: Vec<Annotation>,
}

impl<'a> Page<'a> {
    pub(crate) fn new(
        sc: &'a mut SerializeContext,
        page_index: usize,
        page_settings: PageSettings,
    ) -> Self {
        Self {
            sc,
            page_settings,
            page_index,
            num_mcids: 0,
            page_stream: Stream::empty(),
            annotations: vec![],
        }
    }

    pub(crate) fn root_transform(&self) -> Transform {
        page_root_transform(self.page_settings.surface_size().height())
    }

    /// Add an annotation to the page.
    pub fn add_annotation(&mut self, annotation: Annotation) {
        self.annotations.push(annotation);
    }

    /// Add a tagged annotation to the page.
    pub fn add_tagged_annotation(&mut self, mut annotation: Annotation) -> Identifier {
        let annot_index = self.annotations.len();
        let ai = AnnotationIdentifier::new(self.page_index, annot_index);
        let struct_parent = self.sc.register_annotation_parent(ai);
        annotation.struct_parent = struct_parent;
        self.add_annotation(annotation);

        match struct_parent {
            None => Identifier::dummy(),
            Some(_) => Identifier::new_annotation(self.page_index, annot_index),
        }
    }

    /// Get the surface of the page to draw on. Calling this multiple times
    /// on the same page will reset any previous drawings.
    pub fn surface(&mut self) -> Surface<'_> {
        let mut root_builder = ContentBuilder::new_page(
            self.root_transform(),
            self.page_settings.media_box.is_none(),
            self.sc.compressor.as_mut().and_then(|c| c.spare.take()),
        );

        // Only the root page surface can transfer text to the page job.
        // Recording and validators keep immediate emission. Row forms are
        // enabled only for untagged print jobs. The writer also rejects any
        // active marked content, even when the PDF API allows tagging.
        // Admission to the bounded worker pool must not change which
        // writer the document uses. At saturation, PageStream::Inline
        // runs exactly the same emission and compression job locally.
        if self.sc.recorded.is_none()
            && self.sc.row_forms.is_some()
            && matches!(self.sc.serialize_settings().validator(), crate::configure::Validator::None)
        {
            root_builder.page_text = Some(Box::default());
        }
        root_builder.sheet_width = self.page_settings.surface_size().width();
        let finish_fn = Box::new(|stream, num_mcids| {
            self.page_stream = stream;
            self.num_mcids = num_mcids;
        });

        let page_identifier = if self.sc.serialize_settings().enable_tagging {
            Some(PageTagIdentifier::new(self.page_index, 0))
        } else {
            None
        };

        Surface::new(self.sc, root_builder, page_identifier, finish_fn)
    }

    /// A shorthand for `std::mem::drop`.
    pub fn finish(self) {}
}

pub(crate) fn page_root_transform(height: f32) -> Transform {
    Transform::from_row(1.0, 0.0, 0.0, -1.0, 0.0, height)
}

impl Drop for Page<'_> {
    fn drop(&mut self) {
        // Since we cannot take ownership in `drop`, just make use `mem::take` to pick
        // what we need.
        let annotations = std::mem::take(&mut self.annotations);
        let page_settings = std::mem::take(&mut self.page_settings);

        let struct_parent = self
            .sc
            .register_page_struct_parent(self.page_index, self.num_mcids);

        let stream = std::mem::replace(&mut self.page_stream, Stream::empty());
        let page = InternalPage::new(
            stream,
            self.sc,
            annotations,
            struct_parent,
            page_settings,
            self.page_index,
        );
        self.sc.register_page(page);
    }
}

/// The numbering style of a page label.
#[derive(Debug, Copy, Clone, Eq, PartialEq, Hash)]
pub enum NumberingStyle {
    /// Arabic numerals.
    Arabic,
    /// Lowercase Roman numerals.
    LowerRoman,
    /// Uppercase Roman numerals.
    UpperRoman,
    /// Lowercase letters (a-z, then aa-zz, ...).
    LowerAlpha,
    /// Uppercase letters (A-Z, then AA-ZZ, ...).
    UpperAlpha,
}

impl NumberingStyle {
    fn to_pdf(self) -> pdf_writer::types::NumberingStyle {
        match self {
            NumberingStyle::Arabic => pdf_writer::types::NumberingStyle::Arabic,
            NumberingStyle::LowerRoman => pdf_writer::types::NumberingStyle::LowerRoman,
            NumberingStyle::UpperRoman => pdf_writer::types::NumberingStyle::UpperRoman,
            NumberingStyle::LowerAlpha => pdf_writer::types::NumberingStyle::LowerAlpha,
            NumberingStyle::UpperAlpha => pdf_writer::types::NumberingStyle::UpperAlpha,
        }
    }
}

pub(crate) struct InternalPage {
    pub stream_ref: Ref,
    following_streams: Vec<Ref>,
    pub stream_resources: ResourceDictionary,
    pub stream_chunk: Option<PageStream>,
    pub page_settings: PageSettings,
    pub page_index: usize,
    pub struct_parent: Option<i32>,
    pub bbox: Rect,
    pub annotations: Vec<Annotation>,
}

impl InternalPage {
    pub(crate) fn new(
        mut stream: Stream,
        sc: &mut SerializeContext,
        annotations: Vec<Annotation>,
        struct_parent: Option<i32>,
        page_settings: PageSettings,
        page_index: usize,
    ) -> Self {
        for validation_error in stream.validation_errors {
            sc.register_validation_error(validation_error)
        }

        if let Some(recorded) = &mut sc.recorded {
            let size = page_settings.surface_size();
            let sheet = Sheet::new(std::mem::take(&mut stream.content), &stream.resource_dictionary);
            recorded.pages.push(crate::replay::Page { width: size.width(), height: size.height(), sheet });
            (stream.prefix_len, stream.margin_offsets, stream.counter_cuts) = (0, Vec::new(), Vec::new());
        }
        let stream_ref = sc.new_ref();
        let margin = sc.margin_plan(&stream.content, &stream.margin_offsets, &stream.counter_cuts);
        let (body_end, mut following_streams, mut pending) = match margin {
            Some(plan) => (plan.start, plan.refs, plan.pending),
            None => (stream.content.len(), Vec::new(), Vec::new()),
        };
        let serialize_settings = sc.serialize_settings();
        let stream_resources = std::mem::take(&mut stream.resource_dictionary);

        // Only share byte-identical commands at a recorded operator boundary.
        // Each page supplies its own resource dictionary, including row forms.
        let stitched = sc.row_forms.as_ref().is_some_and(|rows| rows.stitched);
        let repeated = stream_resources.has_rows() || stitched;
        let prefix = (repeated && stream.prefix_len > 0 && stream.prefix_len < body_end)
            .then(|| sc.row_prefix(&stream.content[..stream.prefix_len]))
            .flatten();
        let (first, body_start) = if let Some((id, fresh)) = prefix {
            if fresh {
                pending.push((id, 0..stream.prefix_len));
            }
            following_streams.insert(0, stream_ref);
            (id, stream.prefix_len)
        } else {
            (stream_ref, 0)
        };

        // Short pages can usually refer back to every preceding cell
        // inside DEFLATE's 32 KiB window. Wait for a continuation body
        // larger than that window before spending bytes on text forms.
        // Exclude the first sheet, which may have a large introduction.
        let mut cells = stream.page_text.take().filter(|t| !t.is_empty());
        let body_len = body_end - body_start;
        // A large continuation changes future form admission. Resolve a
        // borderline body now rather than guessing its compressed length.
        let resolved = if stitched && page_index != 0 && body_len <= 32 * 1024
            && cells.as_ref().is_some_and(|t| body_len + t.max_extra() > 32 * 1024)
        {
            cells.take().map(|t| t.emit(&stream.content[body_start..body_end], body_start))
        } else {
            None
        };
        if stitched && page_index != 0 && resolved.as_ref().map_or(body_len, Vec::len) > 32 * 1024 {
            if let Some(rows) = sc.row_forms.as_mut() {
                rows.large_row_stream = true;
            }
        }
        // Deferred annotations may retain a stream until finalization.
        // They must never retain its uncompressed scratch allocation.
        let recycle = sc.compressor.is_some() && annotations.is_empty();
        // New row forms travel with the first page that references them.
        // Assignment of names and references stays on the layout thread.
        let forms = sc.row_forms.as_mut()
            .map(|cache| std::mem::take(&mut cache.pending))
            .unwrap_or_default();
        let returned = sc.compressor.as_mut().and_then(|c| c.returned.take());
        let stream_chunk = PageStream::new(sc.compressor.as_ref(), move |scratch| {
            let mut storage = stream.content;
            let body = &storage[body_start..body_end];
            let expanded = resolved.or_else(|| cells.map(|t| t.emit(body, body_start)));
            let body = expanded.as_deref().unwrap_or(body);
            let page_stream = if repeated && serialize_settings.compress_content_streams && body.len() >= 16384 {
                FilterStreamBuilder::new_for_repeated_page(body, stitched, scratch)
            } else {
                FilterStreamBuilder::new_from_content_stream(body, &serialize_settings)
            }.finish(&serialize_settings);

            // Include every stream in the reservation. Appending the tail
            // to a body-sized Vec would double its capacity on every page.
            let mut extra = 0;
            let margins: smallvec::SmallVec<[_; 2]> = pending.into_iter().map(|(id, range)| {
                // The bounded transform and clip prefix is shared once per
                // document. Avoid a separate zlib allocation on the page
                // worker for a stream about the size of its filter overhead.
                let stream = if body_start != 0 && range.start == 0 && range.end == body_start {
                    FilterStreamBuilder::new_from_uncompressed(&storage[range])
                } else {
                    FilterStreamBuilder::new_for_margin_part(&storage[range], &serialize_settings)
                }.finish(&serialize_settings);
                extra += stream.encoded_data().len() + 112;
                (id, stream)
            }).collect();
            let need = page_stream.encoded_data().len() + 112 + extra + forms.len() * 348;
            let mut chunk = match returned {
                Some(mut previous) => {
                    previous.reset(need);
                    previous
                }
                None => Chunk::with_capacity(need),
            };
            let mut write = |id, stream: &crate::stream::FilterStream<'_>| {
                let mut obj = chunk.stream(id, stream.encoded_data());
                stream.write_filters(obj.deref_mut());
            };
            write(stream_ref, &page_stream);
            drop(page_stream);
            for (id, stream) in margins {
                write(id, &stream);
            }
            for form in forms {
                form.write(&mut chunk);
            }
            let spare = if recycle && chunk.len() <= 128 * 1024 && storage.capacity() <= 512 * 1024 {
                storage.clear();
                Some(storage)
            } else {
                None
            };
            (chunk, spare)
        });

        Self {
            stream_resources,
            stream_ref: first,
            following_streams,
            stream_chunk: Some(stream_chunk),
            struct_parent,
            bbox: stream.bbox,
            annotations,
            page_settings,
            page_index,
        }
    }

    pub(crate) fn serialize(
        self,
        sc: &mut SerializeContext,
        root_ref: Ref,
    ) -> KrillaResult<PageChunks> {
        let mut chunk = Chunk::new();

        let mut annotation_refs = vec![];

        if !self.annotations.is_empty() {
            for annotation in &self.annotations {
                let annot_ref = sc.new_ref();

                let a = annotation.serialize(
                    sc,
                    annot_ref,
                    self.page_settings.surface_size().height(),
                )?;
                chunk.extend(&a);
                annotation_refs.push((annot_ref, OnceCell::new()));
            }
        }

        Ok(self.write_dictionary(sc, root_ref, chunk, annotation_refs))
    }

    pub(crate) fn serialize_plain(self, sc: &mut SerializeContext, root_ref: Ref) -> PageChunks {
        debug_assert!(self.annotations.is_empty());
        self.write_dictionary(sc, root_ref, Chunk::with_capacity(256), Vec::new())
    }

    fn write_dictionary(
        self,
        sc: &mut SerializeContext,
        root_ref: Ref,
        mut chunk: Chunk,
        annotation_refs: Vec<(Ref, OnceCell<Ref>)>,
    ) -> PageChunks {
        let mut page = chunk.page(root_ref);
        if let Some(id) = sc.row_resources(&self.stream_resources) {
            page.pair(pdf_writer::Name(b"Resources"), id);
        } else {
            self.stream_resources
                .to_pdf_resources(&mut page, sc.serialize_settings().pdf_version());
        }

        let transform_rect = |rect: Rect| {
            rect.transform(page_root_transform(
                self.page_settings.surface_size().height(),
            ))
            .unwrap()
        };

        // media box is mandatory, so we need to fall back to the default bbox
        let media_box = transform_rect(self.page_settings.media_box().unwrap_or(self.bbox));
        let media = media_box.to_pdf_rect();
        if cfg!(feature = "chrome-print") && media.x1 == 0. && media.y1 == 0.
            && media.x2 > 0. && media.y2 > 0. {
            // The composer reads decimal coordinates as doubles. Shortest
            // f32 serialization can move a subsequent stamp by a raster row.
            use crate::content::print_edge as edge;
            let bounds = format!("[0 0 {} {}]", edge(media.x2), edge(media.y2));
            page.pair(pdf_writer::Name(b"MediaBox"), crate::content::Decimal(&bounds));
        } else {
            page.media_box(media);
        }

        // the remaining type of box are not mandatory, so we only set them if they are present
        if let Some(crop_box) = self.page_settings.crop_box() {
            let crop_box = transform_rect(crop_box);
            page.crop_box(crop_box.to_pdf_rect());
        }

        if let Some(bleed_box) = self.page_settings.bleed_box() {
            let bleed_box = transform_rect(bleed_box);
            page.bleed_box(bleed_box.to_pdf_rect());
        }

        if let Some(trim_box) = self.page_settings.trim_box() {
            let trim_box = transform_rect(trim_box);
            page.trim_box(trim_box.to_pdf_rect());
        }

        if let Some(art_box) = self.page_settings.art_box() {
            let art_box = transform_rect(art_box);
            page.art_box(art_box.to_pdf_rect());
        }

        if let Some(struct_parent) = self.struct_parent {
            page.struct_parents(struct_parent);
        }

        // Only required for PDF/UA, but might as well always set it.
        if !self.annotations.is_empty()
            && sc.serialize_settings().enable_tagging
            && sc.serialize_settings().pdf_version() >= PdfVersion::Pdf15
        {
            page.tab_order(TabOrder::StructureOrder);
        }

        page.parent(sc.page_tree_ref());
        if self.following_streams.is_empty() {
            page.contents(self.stream_ref);
        } else {
            page.contents_array(std::iter::once(self.stream_ref).chain(self.following_streams));
        }

        if !annotation_refs.is_empty() {
            page.annotations(annotation_refs.iter().map(|(r, _)| *r));
        }

        // Populate the refs for each annotation in page infos.
        let PageInfo::Krilla { annotations, .. } = &mut sc.page_infos_mut()[self.page_index] else {
            unreachable!()
        };
        *annotations = annotation_refs;

        page.finish();

        PageChunks { dictionary: chunk, stream: self.stream_chunk }
    }
}

// A packed page owns the original dictionary and stream bytes in order.
// The separate form also handles late annotations, inline compression
// and the last outstanding job at document finalization.
pub(crate) struct PageChunks {
    pub dictionary: Chunk,
    pub stream: Option<PageStream>,
}

impl PageChunks {
    pub(crate) fn pack(&mut self, lane: &mut Compressor) {
        let Some(PageStream::Pending(output)) = &self.stream else {
            return;
        };
        // Never block here. A pending or failed job still goes through
        // PageStream::wait so errors follow the ordinary finalization path.
        let Some(Some((encoded, _))) = output.get() else {
            return;
        };
        // A large image stream should never be copied just for recycling.
        if encoded.len() > 128 * 1024 {
            return;
        }
        // The dictionary already owns the first object and its offset.
        // Append the completed stream directly before recycling its storage.
        self.dictionary.extend(encoded);
        if let Some(stream) = self.stream.take() {
            lane.recycle_stream(stream);
        }
    }
}

/// A page label.
#[derive(Debug, Hash, Eq, PartialEq, Default, Clone)]
pub struct PageLabel {
    /// The numbering style of the page label.
    pub(crate) style: Option<NumberingStyle>,
    /// The prefix of the page label.
    pub(crate) prefix: Option<String>,
    /// The numeric value of the page label.
    pub(crate) offset: Option<NonZeroU32>,
}

impl PageLabel {
    /// Create a new page label.
    pub fn new(
        style: Option<NumberingStyle>,
        prefix: Option<String>,
        offset: Option<NonZeroU32>,
    ) -> Self {
        Self {
            style,
            prefix,
            offset,
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.style.is_none() && self.prefix.is_none() && self.offset.is_none()
    }

    pub(crate) fn serialize(&self, root_ref: Ref) -> Chunk {
        let mut chunk = Chunk::new();
        let mut label = chunk
            .indirect(root_ref)
            .start::<pdf_writer::writers::PageLabel>();

        if let Some(style) = self.style {
            label.style(style.to_pdf());
        }

        if let Some(prefix) = &self.prefix {
            label.prefix(TextStr(prefix));
        }

        if let Some(offset) = self.offset.and_then(|o| i32::try_from(o.get()).ok()) {
            label.offset(offset);
        }

        label.finish();

        chunk
    }
}

#[derive(Hash)]
pub(crate) struct PageLabelContainer<'a> {
    labels: &'a [PageLabel],
}

impl<'a> PageLabelContainer<'a> {
    pub(crate) fn new(labels: &'a [PageLabel]) -> Option<Self> {
        if labels.iter().all(|f| f.is_empty()) {
            None
        } else {
            Some(PageLabelContainer { labels })
        }
    }

    pub(crate) fn serialize(&self, sc: &mut SerializeContext, root_ref: Ref) -> Chunk {
        // Will always contain at least one entry, since we ensured that a PageLabelContainer cannot
        // be empty
        let mut filtered_entries = vec![];
        let mut prev: Option<PageLabel> = None;

        for (i, label) in self.labels.iter().enumerate() {
            if let Some(n_prev) = &prev {
                if n_prev.style != label.style
                    || n_prev.prefix != label.prefix
                    || n_prev.offset.map(|n| n.get()) != label.offset.map(|n| n.get() + 1)
                {
                    filtered_entries.push((i, label.clone()));
                    prev = Some(label.clone());
                }
            } else {
                filtered_entries.push((i, label.clone()));
                prev = Some(label.clone());
            }
        }

        let mut chunk = Chunk::new();
        let mut num_tree = chunk.indirect(root_ref).start::<NumberTree<Ref>>();
        let mut nums = num_tree.nums();

        for (page_num, label) in filtered_entries {
            let label_ref = sc.register_page_label(label);
            nums.insert(page_num as i32, label_ref);
        }

        nums.finish();
        num_tree.finish();

        chunk
    }
}
