//! Drawing to a non-page context.
//!
//! In 90% of the cases, you will not have to use streams. In most cases,
//! all you need to do when using this crate is to first construct a document,
//! and then add new pages to the document and use the [`Page::surface`] method to get
//! access to the drawing context. However, there are cases when you don't want to
//! draw on the main page surface, but instead you want to create a "sub-surface"
//! where you can draw independently of the main page contents. This is what streams
//! are there for. Currently, there are only two situations where you need to do that:
//!
//! - When using masks and defining the contents of the mask.
//! - When using a pattern fill or stroke and defining the contents of the pattern.
//!
//! If you want to do any of the two above, you need to call the [`Surface::stream_builder`] method
//! of the current surface. The stream builder represents a kind of sub-context that is
//! independent of the main surface you are working with. Once you have a stream builder, you
//! can once again invoke the [`StreamBuilder::surface`] method, and use this new surface to define the contents
//! of your mask/pattern. In the end, you can call [`StreamBuilder::finish`] which will return a [`Stream`] object.
//! This [`Stream`] object contains the encoded instructions of the mask/pattern, which you can
//! then use to create new [`Pattern`]/[`Mask`] objects.
//!
//! [`Page::surface`]: crate::page::Page::surface
//! [`Surface::stream_builder`]: crate::surface::Surface::stream_builder
//! [`Pattern`]: crate::graphics::paint::Pattern
//! [`Mask`]: crate::graphics::mask::Mask

use std::borrow::Cow;
use std::ops::DerefMut;

use flate2::write::ZlibEncoder;
use flate2::Compression;
use pdf_writer::{Array, Dict, Name};

use crate::configure::ValidationError;
use crate::content::ContentBuilder;
use crate::geom::{Rect, Transform};
use crate::resource::{ResourceDictionary, ResourceDictionaryBuilder};
use crate::serialize::SerializeContext;
use crate::surface::Surface;
use crate::SerializeSettings;

/// A stream.
///
/// See the module description for an explanation of its purpose.
// The only reason we implement clone for this type is that in some cases,
// we might need to clone a pattern (including its stream)
#[derive(Debug, Hash, Eq, PartialEq, Clone)]
pub struct Stream {
    pub(crate) page_text: Option<Box<crate::content::PageText>>,
    pub(crate) content: Vec<u8>,
    pub(crate) prefix_len: usize,
    pub(crate) margin_offsets: Vec<usize>,
    pub(crate) counter_cuts: Vec<usize>,
    pub(crate) bbox: Rect,
    // Important: Each object that uses a stream must ensure to pass on the validation
    // errors to the `SerializeContext` at some point. Currently, only `Mask`,
    // `TilingPattern`, `InternalPage` and `XObject` require that.
    pub(crate) validation_errors: Vec<ValidationError>,
    pub(crate) resource_dictionary: ResourceDictionary,
    pub(crate) uses_mask: bool,
}

impl Stream {
    pub(crate) fn new(
        content: Vec<u8>,
        bbox: Rect,
        validation_errors: Vec<ValidationError>,
        resource_dictionary: ResourceDictionary,
        uses_mask: bool,
    ) -> Self {
        Self {
            content,
            page_text: None,
            prefix_len: 0,
            margin_offsets: Vec::new(),
            counter_cuts: Vec::new(),
            bbox,
            validation_errors,
            resource_dictionary,
            uses_mask,
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.content.is_empty()
    }

    pub(crate) fn empty() -> Self {
        Self {
            content: vec![],
            page_text: None,
            prefix_len: 0,
            margin_offsets: Vec::new(),
            counter_cuts: Vec::new(),
            bbox: Rect::from_xywh(0.0, 0.0, 0.0, 0.0).unwrap(),
            validation_errors: vec![],
            resource_dictionary: ResourceDictionaryBuilder::new().finish(),
            uses_mask: false,
        }
    }
}

/// A builder to create streams.
pub struct StreamBuilder<'a> {
    sc: &'a mut SerializeContext,
    /// The pattern cell to return to afterwards.
    outer: Option<Transform>,
    stream: Stream,
}

impl<'a> StreamBuilder<'a> {
    pub(crate) fn new(sc: &'a mut SerializeContext) -> Self {
        Self {
            outer: sc.cell,
            sc,
            stream: Stream::empty(),
        }
    }

    pub(crate) fn in_cell(mut self, place: Transform) -> Self {
        self.outer = self.sc.cell.replace(place);
        self
    }

    /// Get the surface of the stream builder.
    pub fn surface(&mut self) -> Surface<'_> {
        // Stream builders cannot have any tags since we always pass a dummy
        // identifier. Only main page content streams can have one.
        let finish_fn = Box::new(|stream, _| {
            self.stream = stream;
        });

        Surface::new(
            self.sc,
            ContentBuilder::new(Transform::identity(), true),
            None,
            finish_fn,
        )
    }

    /// Turn the stream builder into a stream.
    pub fn finish(self) -> Stream {
        self.sc.cell = self.outer;
        self.stream
    }
}

/// A PDF stream filter.
#[derive(Debug, Copy, Clone)]
pub(crate) enum StreamFilter {
    Flate,
    FlateMemoized,
    AsciiHex,
    Dct,
}

impl StreamFilter {
    pub(crate) fn to_name(self) -> Name<'static> {
        match self {
            Self::AsciiHex => Name(b"ASCIIHexDecode"),
            Self::Flate => Name(b"FlateDecode"),
            Self::FlateMemoized => Name(b"FlateDecode"),
            Self::Dct => Name(b"DCTDecode"),
        }
    }

    pub(crate) fn is_binary(&self) -> bool {
        match self {
            StreamFilter::Flate => true,
            StreamFilter::FlateMemoized => true,
            StreamFilter::AsciiHex => false,
            StreamFilter::Dct => true,
        }
    }
}

impl StreamFilter {
    #[track_caller]
    pub(crate) fn apply(&self, content: &[u8]) -> Vec<u8> {
        match self {
            StreamFilter::Flate => deflate_encode(content),
            StreamFilter::FlateMemoized => deflate_encode_memoized(content),
            StreamFilter::AsciiHex => hex_encode(content),
            // Note: We don't actually encode manually with DCT, because
            // this is only used for JPEG images which are already encoded,
            // so this shouldn't be called at all.
            StreamFilter::Dct => panic!("can't apply dct decode"),
        }
    }
}

/// Allows us to keep track of the filters that a stream has and
/// apply them in an orderly fashion.
#[derive(Debug, Clone)]
pub(crate) enum StreamFilters {
    None,
    Single(StreamFilter),
    Multiple(Vec<StreamFilter>),
}

impl StreamFilters {
    pub(crate) fn add(&mut self, stream_filter: StreamFilter) {
        match self {
            StreamFilters::None => *self = StreamFilters::Single(stream_filter),
            StreamFilters::Single(cur) => {
                *self = StreamFilters::Multiple(vec![*cur, stream_filter])
            }
            StreamFilters::Multiple(cur) => cur.push(stream_filter),
        }
    }

    pub(crate) fn is_binary(&self) -> bool {
        match self {
            StreamFilters::None => false,
            StreamFilters::Single(s) => s.is_binary(),
            StreamFilters::Multiple(m) => m.last().unwrap().is_binary(),
        }
    }
}

pub(crate) struct FilterStreamBuilder<'a> {
    content: Cow<'a, [u8]>,
    filters: StreamFilters,
}

impl<'a> FilterStreamBuilder<'a> {
    fn empty(content: &'a [u8]) -> Self {
        Self {
            content: Cow::Borrowed(content),
            filters: StreamFilters::None,
        }
    }

    pub(crate) fn new_from_content_stream(
        content: &'a [u8],
        serialize_settings: &SerializeSettings,
    ) -> Self {
        let mut filter_stream = Self::empty(content);

        if serialize_settings.compress_content_streams {
            filter_stream.add_filter(StreamFilter::FlateMemoized);
        }

        filter_stream
    }

    /// A single digit and its position can cost less than the filter
    /// dictionary and zlib framing. Borrow those commands directly and
    /// avoid allocating a second compressor for tiny counter segments.
    pub(crate) fn new_for_margin_part(
        content: &'a [u8], settings: &SerializeSettings,
    ) -> Self {
        if content.len() <= 96 || !settings.compress_content_streams {
            return Self::empty(content);
        }
        // Short counter tails otherwise allocate a fresh fallback encoder
        // on the page worker. Share its normal workspace, but start a new
        // independent zlib member for each tail.
        if content.len() < 256 {
            return Self {
                content: Cow::Owned(deflate_member(content, 0)),
                filters: StreamFilters::Single(StreamFilter::Flate),
            };
        }
        Self::new_from_content_stream(content, settings)
    }

    pub(crate) fn new_for_repeated_page(
        data: &[u8],
        stitched: bool,
        scratch: &'a mut PageScratch,
    ) -> Self {
        let encoded = if stitched { scratch.compress(data) } else { None };
        Self {
            content: encoded.map(Cow::Borrowed)
                .unwrap_or_else(|| Cow::Owned(deflate_content(data, true))),
            filters: StreamFilters::Single(StreamFilter::Flate),
        }
    }

    pub(crate) fn new_from_deflated(content: &'a [u8]) -> Self {
        let mut filter_stream = Self::empty(content);
        filter_stream.add_unapplied_filter(StreamFilter::Flate);

        filter_stream
    }

    pub(crate) fn new_from_binary_data(content: &'a [u8]) -> Self {
        let mut filter_stream = Self::empty(content);
        filter_stream.add_filter(StreamFilter::Flate);

        filter_stream
    }

    pub(crate) fn cmap(content: &'a [u8], settings: &SerializeSettings) -> FilterStream<'a> {
        let builder = if settings.compress_content_streams {
            Self::new_from_cmap(content)
        } else {
            Self::new_from_uncompressed(content)
        };
        builder.finish(settings)
    }

    // Repeated templates often produce the same small ToUnicode programs.
    // Cache the transport encoding only, after all glyph mappings and
    // validation have run. Neither font identity nor a glyph list is a
    // sufficient key for ligatures or alternative Unicode sequences.
    fn new_from_cmap(content: &'a [u8]) -> Self {
        // Keep the same payload budget for both many small subsets and
        // a handful of large ones. A repeated batch may use several faces
        // per document. Compare complete programs, including UTF-16 sequences.
        const BUDGET: usize = 56 * 1024;
        type Entry = (Box<[u8]>, Box<[u8]>);
        thread_local! {
            static MAPS: std::cell::RefCell<Vec<Entry>> =
                const { std::cell::RefCell::new(Vec::new()) };
        }
        if content.len() > 4096 {
            return Self::new_auto_compressed(content);
        }
        MAPS.with_borrow_mut(|maps| {
            if let Some((_, bytes)) = maps.iter().rev().find(|(raw, _)| raw.as_ref() == content) {
                return Self {
                    content: Cow::Owned(bytes.to_vec()),
                    filters: StreamFilters::Single(StreamFilter::Flate),
                };
            }
            let stream = Self::new_auto_compressed(content);
            if let StreamFilters::Single(StreamFilter::Flate) = stream.filters {
                let mut remaining = BUDGET - content.len() - stream.content.len();
                let keep = maps.iter().rev().take(31).take_while(|(raw, encoded)| {
                    let bytes = raw.len() + encoded.len();
                    if bytes > remaining {
                        return false;
                    }
                    remaining -= bytes;
                    true
                }).count();
                maps.drain(..maps.len() - keep);
                maps.push((content.into(), stream.content.as_ref().into()));
            }
            stream
        })
    }

    pub(crate) fn new_auto_compressed(content: &'a [u8]) -> Self {
        let filter_stream = Self::new_from_binary_data(content);

        const MAX_COMPRESSED_SIZE: usize = 75;
        if content.is_empty()
            || 100 * filter_stream.content.len() / content.len() > MAX_COMPRESSED_SIZE
        {
            return Self::empty(content);
        }

        filter_stream
    }

    pub(crate) fn new_from_uncompressed(content: &'a [u8]) -> Self {
        Self::empty(content)
    }

    pub(crate) fn new_from_jpeg_data(content: &'a [u8], deflated: bool) -> Self {
        let mut filter_stream = Self::empty(content);
        // JPEG data already is DCT encoded.
        filter_stream.add_unapplied_filter(StreamFilter::Dct);
        // write_filters reverses encoding order for PDF decoding.
        if deflated {
            filter_stream.add_unapplied_filter(StreamFilter::Flate);
        }

        filter_stream
    }

    pub(crate) fn finish(mut self, serialize_settings: &SerializeSettings) -> FilterStream<'a> {
        // Page text is binary even without a compression filter.
        if serialize_settings.ascii_compatible && (self.filters.is_binary() || !self.content.is_ascii()) {
            self.add_filter(StreamFilter::AsciiHex);
        }

        FilterStream {
            content: self.content,
            filters: self.filters,
        }
    }

    fn add_filter(&mut self, filter: StreamFilter) {
        self.content = Cow::Owned(filter.apply(&self.content));
        self.filters.add(filter);
    }

    fn add_unapplied_filter(&mut self, filter: StreamFilter) {
        self.filters.add(filter);
    }
}

pub(crate) struct FilterStream<'a> {
    content: Cow<'a, [u8]>,
    filters: StreamFilters,
}

impl FilterStream<'_> {
    pub(crate) fn encoded_data(&self) -> &[u8] {
        &self.content
    }

    pub(crate) fn write_filters<'b, T>(&self, mut dict: T)
    where
        T: DerefMut<Target = Dict<'b>>,
    {
        match &self.filters {
            StreamFilters::None => {}
            StreamFilters::Single(filter) => {
                dict.deref_mut().pair(Name(b"Filter"), filter.to_name());
            }
            StreamFilters::Multiple(filters) => {
                dict.deref_mut()
                    .insert(Name(b"Filter"))
                    .start::<Array>()
                    .items(filters.iter().map(|f| f.to_name()).rev());
            }
        }
    }
}

#[cfg_attr(feature = "comemo", comemo::memoize)]
fn deflate_encode_memoized(data: &[u8]) -> Vec<u8> {
    deflate_content(data, cfg!(feature = "compact-pdf"))
}

// A cache miss is on the first-render path. Avoid initializing another
// compressor in the default build. Compact builds can amortize stronger
// compression across renders of an identical subset.
pub(crate) fn deflate_subset(data: &[u8], cacheable: bool) -> Vec<u8> {
    if !cacheable || data.len() < 16384 || !cfg!(feature = "compact-streams") {
        return deflate_encode(data);
    }
    if cfg!(feature = "compact-pdf") {
        return deflate_content(data, true);
    }
    {
        use libdeflater::{CompressionLvl, Compressor};
        thread_local! {
            static FONTS: std::cell::RefCell<Compressor> = std::cell::RefCell::new(
                Compressor::new(CompressionLvl::new(2).unwrap())
            );
        }
        if let Some(output) = FONTS.with_borrow_mut(|c| compress_member(c, data)) {
            return output;
        }
    }
    deflate_encode(data)
}

mod row_deflate;
pub(crate) use row_deflate::PageScratch;

fn deflate_content(data: &[u8], dense: bool) -> Vec<u8> {
    // Large drawing streams have repeated paths, graphics states and text
    // operators. Keep the fast path for short streams and image payloads.
    if dense && data.len() >= 16384 {
        use libdeflater::{CompressionLvl, Compressor};
        thread_local! {
            static CONTENT: std::cell::RefCell<Compressor> = std::cell::RefCell::new(
                Compressor::new(CompressionLvl::new(4).unwrap())
            );
        }
        if let Some(output) = CONTENT.with_borrow_mut(|c| compress_member(c, data)) {
            return output;
        }
    }
    deflate_encode(data)
}

fn compress_member(engine: &mut libdeflater::Compressor, data: &[u8]) -> Option<Vec<u8>> {
    let mut buf = vec![0; engine.zlib_compress_bound(data.len())];
    let len = engine.zlib_compress(data, &mut buf).ok()?;
    buf.truncate(len);
    Some(buf)
}

pub(crate) fn deflate_encode(data: &[u8]) -> Vec<u8> {
    deflate_member(data, 256)
}

pub(crate) fn deflate_member(data: &[u8], threshold: usize) -> Vec<u8> {
    use std::io::Write;

    // PDF Flate streams are independent zlib members. Reuse the encoder
    // workspace on this thread, never the dictionary or compressed data.
    if data.len() >= threshold {
        use libdeflater::{CompressionLvl, Compressor};
        thread_local! {
            static DEFLATER: std::cell::RefCell<Compressor> = std::cell::RefCell::new(
                Compressor::new(CompressionLvl::new(1).unwrap())
            );
        }
        if let Some(encoded) = DEFLATER.with_borrow_mut(|c| compress_member(c, data)) {
            return encoded;
        }
    }

    // Retain the existing small-stream and fallback encoder.
    let level = if data.len() >= 4096 { 1 } else { 6 };
    let mut e = ZlibEncoder::new(Vec::new(), Compression::new(level));
    e.write_all(data).unwrap();
    e.finish().unwrap()
}

fn hex_encode(data: &[u8]) -> Vec<u8> {
    use std::fmt::Write;

    const COLUMNS: usize = 35;
    let len = data.len();
    let capacity = 2 * len + len / COLUMNS;
    let mut output = String::with_capacity(capacity);
    for (index, byte) in data.iter().enumerate() {
        write!(output, "{byte:02X}").unwrap();
        if index % COLUMNS == COLUMNS - 1 {
            output.push('\n');
        }
    }
    output.into_bytes()
}
