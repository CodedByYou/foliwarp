use crate::events::handle_dom_event;
use crate::font_metrics::BlitzFontMetricsProvider;
use crate::layout::construct::{
    ConstructionTask, ConstructionTaskData, ConstructionTaskResult, ConstructionTaskResultData,
    build_inline_layout_into, collect_layout_children,
};
use crate::layout::damage::{ALL_DAMAGE, CONSTRUCT_BOX, CONSTRUCT_DESCENDENT, CONSTRUCT_FC};
use crate::mutator::ViewportMut;
use crate::net::{CssHandler, Resource, StylesheetLoader};
use crate::node::{ImageData, NodeFlags, RasterImageData, SpecialElementData, Status, TextBrush, TextLayout};
use crate::stylo_to_cursor_icon::stylo_to_cursor_icon;
use crate::traversal::TreeTraverser;
use crate::url::DocumentUrl;
use crate::util::ImageType;
use crate::{
    DEFAULT_CSS, DocumentConfig, DocumentMutator, DummyHtmlParserProvider, ElementData,
    EventDriver, HtmlParserProvider, NON_INCREMENTAL, Node, NodeData, NoopEventHandler,
    TextNodeData,
};
use blitz_traits::devtools::DevtoolSettings;
use blitz_traits::events::{DomEvent, HitResult, UiEvent};
use blitz_traits::navigation::{DummyNavigationProvider, NavigationProvider};
use blitz_traits::net::{DummyNetProvider, NetProvider, Request, SharedProvider};
use blitz_traits::shell::{ColorScheme, DummyShellProvider, ShellProvider, Viewport};
use cursor_icon::CursorIcon;
use debug_timer::debug_timer;
use linebender_resource_handle::Blob;
use markup5ever::local_name;
use parley::{FontContext, LayoutContext};
use selectors::{Element, matching::QuirksMode};
use slab::Slab;
use std::any::Any;
use std::cell::RefCell;
use std::collections::{BTreeMap, Bound, HashMap};
use std::ops::{Deref, DerefMut};
use std::str::FromStr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::Context as TaskContext;
use style::Atom;
use style::animation::DocumentAnimationSet;
use style::attr::{AttrIdentifier, AttrValue};
use style::data::{ElementData as StyloElementData, ElementStyles};
use style::media_queries::MediaType;
use style::properties::ComputedValues;
use style::properties::style_structs::Font;
use style::queries::values::PrefersColorScheme;
use style::selector_parser::ServoElementSnapshot;
use style::servo_arc::Arc as ServoArc;
use style::values::GenericAtomIdent;
use style::values::computed::Overflow;
use style::{
    dom::{TDocument, TNode},
    media_queries::{Device, MediaList},
    selector_parser::SnapshotMap,
    shared_lock::{SharedRwLock, StylesheetGuards},
    stylesheets::{AllowImportRules, DocumentStyleSheet, Origin, Stylesheet},
    stylist::Stylist,
};
use taffy::AvailableSpace;
use url::Url;

#[cfg(feature = "parallel-construct")]
use rayon::prelude::*;

thread_local! {
    static LAYOUT_CTX: RefCell<Option<Box<LayoutContext<TextBrush>>>> = const { RefCell::new(None) };
    static FONT_CTX: RefCell<Option<Box<FontContext>>> = const { RefCell::new(None) };
    static SPARE_LAYOUT: std::cell::Cell<Option<Box<LayoutContext<TextBrush>>>> = const { std::cell::Cell::new(None) };
}

// One idle layout context per thread. Its shaping tables and plans belong to
// the registered fonts, which outlive a document or a page header.
pub(crate) struct SharedLayout(Option<Box<LayoutContext<TextBrush>>>);

impl SharedLayout {
    fn take() -> Self {
        Self(Some(SPARE_LAYOUT.take().unwrap_or_else(|| Box::new(LayoutContext::new()))))
    }
}

impl Deref for SharedLayout {
    type Target = LayoutContext<TextBrush>;
    fn deref(&self) -> &Self::Target {
        self.0.as_ref().unwrap()
    }
}

impl DerefMut for SharedLayout {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.0.as_mut().unwrap()
    }
}

impl Drop for SharedLayout {
    fn drop(&mut self) {
        if let Some(mut ctx) = self.0.take() {
            ctx.trim();
            // The thread may be shutting down.
            let _ = SPARE_LAYOUT.try_with(|slot| slot.set(Some(ctx)));
        }
    }
}

#[cfg(feature = "incremental")]
use style::selector_parser::RestyleDamage;

/// Abstraction over wrappers around [`BaseDocument`] to allow for them all to
/// be driven by [`blitz-shell`](https://docs.rs/blitz-shell)
pub trait Document: Deref<Target = BaseDocument> + DerefMut + 'static {
    /// Update the [`Document`] in response to a [`UiEvent`] (click, keypress, etc)
    fn handle_ui_event(&mut self, event: UiEvent) {
        let mut driver = EventDriver::new((*self).mutate(), NoopEventHandler);
        driver.handle_ui_event(event);
    }

    /// Poll any pending async operations, and flush changes to the underlying [`BaseDocument`]
    fn poll(&mut self, task_context: Option<TaskContext>) -> bool {
        // Default implementation does nothing
        let _ = task_context;
        false
    }

    fn as_any_mut(&mut self) -> &mut dyn Any;

    /// Get the [`Document`]'s id
    fn id(&self) -> usize {
        self.id
    }
}

/// The built-in sheet without what only the `rules` and `bordercolor`
/// attributes of a table can bring in. Those selectors end in a plain cell or
/// row, so each of them is tried on every one, up to the table and back.
fn plain_tables_css() -> &'static str {
    static CSS: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
        const FROM: &str = "/* table attributes only, see plain_tables_css */";
        const TO: &str = "/* end of table attributes */";
        let mut css = DEFAULT_CSS.to_owned();
        while let (Some(from), Some(to)) = (css.find(FROM), css.find(TO)) {
            css.replace_range(from..to + TO.len(), "");
        }
        css
    });
    &CSS
}

// This is a subset of the built-in HTML stylesheet, never author CSS.
// Every removed selector requires one of the elements checked below.
// Keep the original order and use the complete UA before resolving any
// document containing those elements. If the sheet changes, fail open.
fn print_defaults_css() -> &'static str {
    static CSS: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
        let mut css = plain_tables_css().to_owned();
        for (start, end) in [
            ("/* https://html.spec.whatwg.org/#bidi-rendering */", "/* To ensure http://"),
            ("/* lists */", "/* leafs */"),
            ("/* <dialog> element styles */", "/* Shadow DOM v1"),
        ] {
            let Some((from, to)) = css.find(start).zip(css.find(end)) else {
                return plain_tables_css().to_owned();
            };
            if from >= to { return plain_tables_css().to_owned(); }
            css.replace_range(from..to, "");
        }
        css
    });
    &CSS
}

fn needs_extended_defaults(name: &markup5ever::LocalName) -> bool {
    matches!(*name, local_name!("input") | local_name!("select") | local_name!("textarea")
        | local_name!("button") | local_name!("ul") | local_name!("ol")
        | local_name!("li") | local_name!("dir") | local_name!("menu") | local_name!("dl")
        | local_name!("dialog") | local_name!("marquee") | local_name!("ruby")
        | local_name!("rb") | local_name!("rt") | local_name!("rtc"))
}

/// The built-in sheet as parsed for a base URL, for the next print document
/// on this thread. The lock is free once the lease has ended.
struct CachedUa {
    shared_defaults: bool,
    url: DocumentUrl,
    lock: SharedRwLock,
    plain: DocumentStyleSheet,
    full: Option<DocumentStyleSheet>,
    lease: std::sync::Weak<()>,
    styles: Option<Arc<Mutex<PrintStyles>>>,
}

thread_local! {
    static PRINT_UA: std::cell::RefCell<[Option<CachedUa>; 2]> = const { std::cell::RefCell::new([None, None]) };
}

// Scoped to a single thread and the same Stylo lock, only across
// sequential print documents. The full source is the key. No computed
// style, node, layout, image, font selection or per-document media state.
#[derive(Default)]
struct PrintStyles {
    nested: bool,
    entries: std::collections::VecDeque<(Box<str>, DocumentStyleSheet, usize)>,
    bytes: usize,
}

impl PrintStyles {
    fn lookup(&mut self, css: &str, doc: usize) -> Option<DocumentStyleSheet> {
        let i = self.entries.iter().position(|(key, _, _)| key.as_ref() == css)?;
        let mut entry = self.entries.remove(i)?;
        // Duplicated tags within one document require independent rule trees.
        let hit = (entry.2 != doc).then(|| entry.1.clone());
        entry.2 = doc;
        self.entries.push_front(entry);
        hit
    }

    fn remember(&mut self, css: &str, sheet: &DocumentStyleSheet, doc: usize) {
        if self.entries.iter().any(|(key, _, _)| key.as_ref() == css) { return; }
        // A print document can have many small style elements. Keep
        // the aggregate 256 KiB source budget across both active depths.
        let budget = if self.nested { 64 } else { 192 } * 1024;
        if css.len() > budget { return; }
        while self.entries.len() >= 32 || self.bytes + css.len() > budget {
            let Some((old, _, _)) = self.entries.pop_back() else { return };
            self.bytes -= old.len();
        }
        self.bytes += css.len();
        self.entries.push_front((css.into(), sheet.clone(), doc));
    }
}

/// A bounded pair of rule indexes for alternating header and footer layouts.
/// Owned by one print job, never shared between workers or requests.
#[derive(Default)]
pub struct MarginCascade(Vec<Box<MarginRules>>);

struct MarginRules {
    ua: DocumentStyleSheet,
    sheets: Vec<DocumentStyleSheet>,
    stylist: Stylist,
}

impl MarginCascade {
    fn ua(doc: &BaseDocument) -> Option<&DocumentStyleSheet> {
        if doc.ua_stylesheets.len() != 1 || !(1..=4).contains(&doc.nodes_to_stylesheet.len()) {
            return None;
        }
        doc.ua_stylesheets.first().filter(|(css, _)| css == DEFAULT_CSS).map(|(_, sheet)| sheet)
    }

    pub fn restore(&mut self, doc: &mut BaseDocument) {
        let Some(ua) = Self::ua(doc) else { return };
        // UA identity guarantees the same lock. Require the exact ordered
        // author rule trees from PrintStyles too, including any strip CSS.
        let Some(index) = self.0.iter().position(|entry| {
            ServoArc::ptr_eq(&ua.0, &entry.ua.0)
                && entry.sheets.len() == doc.nodes_to_stylesheet.len()
                && doc.nodes_to_stylesheet.values().zip(&entry.sheets)
                    .all(|(a,b)| ServoArc::ptr_eq(&a.0.contents, &b.0.contents))
        }) else { return };
        let entry = *self.0.remove(index);
        for ((&id, current), sheet) in doc.nodes_to_stylesheet.iter_mut().zip(entry.sheets) {
            doc.nodes[id].element_data_mut().unwrap().special_data =
                SpecialElementData::Stylesheet(sheet.clone());
            *current = sheet;
        }
        doc.stylist = entry.stylist;
        // Re-evaluate media queries and root units with the new viewport
        // and font context. Nodes and computed values are always fresh.
        doc.set_stylist_device(make_device(&doc.viewport, doc.font_ctx.clone()));
    }

    pub fn save(&mut self, doc: BaseDocument) {
        let Some(ua) = Self::ua(&doc) else { return };
        if self.0.len() == 2 { self.0.remove(0); }
        self.0.push(Box::new(MarginRules {
            ua: ua.clone(),
            sheets: doc.nodes_to_stylesheet.into_values().collect(),
            stylist: doc.stylist,
        }));
    }
}

pub struct BaseDocument {
    print_styles: Option<Arc<Mutex<PrintStyles>>>,
    embedded_font_bytes: usize,
    // A print content box may be fractional even when the viewport is integral.
    pub(crate) print_inline_size: Option<f32>,
    pub print_block_size: Option<f32>,
    pub print_offset: (f32,f32),
    pub(crate) sheet_counters: Option<Box<HashMap<usize, [i32; 2]>>>,
    /// A signed grid line cannot describe the computed table. Sticky for
    /// this document so a subsequent relayout cannot hide lost rows.
    pub table_limit_error: Option<&'static str>,
    /// ID of the document
    id: usize,

    // Config
    /// Base url for resolving linked resources (stylesheets, images, fonts, etc)
    pub(crate) url: DocumentUrl,
    // Devtool settings. Currently used to render debug overlays
    pub(crate) devtool_settings: DevtoolSettings,
    // Viewport details such as the dimensions, HiDPI scale, and zoom factor,
    pub(crate) viewport: Viewport,
    // Scroll within our viewport
    pub(crate) viewport_scroll: crate::Point<f64>,

    /// A slab-backed tree of nodes
    ///
    /// We pin the tree to a guarantee to the nodes it creates that the tree is stable in memory.
    /// There is no way to create the tree - publicly or privately - that would invalidate that invariant.
    #[cfg(feature = "headless-pdf")]
    pub(crate) nodes: PrintNodes,
    #[cfg(not(feature = "headless-pdf"))]
    pub(crate) nodes: Box<Slab<Node>>,

    // Stylo
    /// The Stylo engine
    pub(crate) stylist: Stylist,
    pub(crate) animations: DocumentAnimationSet,
    /// Stylo shared lock
    pub(crate) guard: SharedRwLock,
    pub(crate) ua_guard: SharedRwLock,
    // Prevent reuse of this sheet's style lock while a document is live.
    ua_lease: Option<Arc<()>>,
    /// The built-in sheet lacks the rules for table attributes.
    plain_tables: bool,
    compact_defaults: bool,
    /// Stylo invalidation map. We insert into this map prior to mutating nodes.
    pub(crate) snapshots: SnapshotMap,

    // Parley contexts
    /// A Parley font context
    #[cfg(all(feature = "headless-pdf", feature = "svg"))]
    pub(crate) svg_fonts: crate::svg_fonts::Sources,
    pub(crate) font_ctx: Arc<Mutex<parley::FontContext>>,
    /// A Parley layout context
    pub(crate) layout_ctx: SharedLayout,

    /// The node which is currently hovered (if any)
    pub(crate) hover_node_id: Option<usize>,
    /// The node which is currently focussed (if any)
    pub(crate) focus_node_id: Option<usize>,
    /// The node which is currently active (if any)
    pub(crate) active_node_id: Option<usize>,
    /// The node which recieved a mousedown event (if any)
    pub(crate) mousedown_node_id: Option<usize>,

    /// Whether there are active CSS animations/transitions (so we should re-render every frame)
    pub(crate) has_active_animations: bool,
    /// Whether there is a <canvas> element in the DOM (so we should re-render every frame)
    pub(crate) has_canvas: bool,

    /// Map of node ID's for fast lookups
    pub(crate) nodes_to_id: HashMap<String, usize>,
    /// Map of `<style>` and `<link>` node IDs to their associated stylesheet
    pub(crate) nodes_to_stylesheet: BTreeMap<usize, DocumentStyleSheet>,
    /// Stylesheets added by the useragent
    /// where the key is the hashed CSS
    // Rarely more than one. Hashing the built-in sheet costs more than
    // laying out a page number.
    pub(crate) ua_stylesheets: Vec<(std::borrow::Cow<'static, str>, DocumentStyleSheet)>,
    /// Map from form control node ID's to their associated forms node ID's
    pub(crate) controls_to_form: HashMap<usize, usize>,
    /// Set of changed nodes for updating the accessibility tree
    pub(crate) created_any_node: bool,
    /// Set of changed nodes for updating the accessibility tree
    pub(crate) deferred_construction_nodes: Vec<ConstructionTask>,

    // Service providers
    /// Network provider. Can be used to fetch assets.
    pub net_provider: Arc<dyn NetProvider<Resource>>,
    /// Navigation provider. Can be used to navigate to a new page (bubbles up the event
    /// on e.g. clicking a Link)
    pub navigation_provider: Arc<dyn NavigationProvider>,
    /// Shell provider. Can be used to request a redraw or set the cursor icon
    pub shell_provider: Arc<dyn ShellProvider>,
    /// HTML parser provider. Used to parse HTML for setInnerHTML
    pub html_parser_provider: Arc<dyn HtmlParserProvider>,
}

pub(crate) fn make_device(viewport: &Viewport, font_ctx: Arc<Mutex<FontContext>>) -> Device {
    let width = viewport.window_size.0 as f32 / viewport.scale();
    let height = viewport.window_size.1 as f32 / viewport.scale();
    let viewport_size = euclid::Size2D::new(width, height);
    let device_pixel_ratio = euclid::Scale::new(viewport.scale());

    Device::new(
        MediaType::print(),
        selectors::matching::QuirksMode::NoQuirks,
        viewport_size,
        device_pixel_ratio,
        Box::new(BlitzFontMetricsProvider { font_ctx }),
        ComputedValues::initial_values_with_font_override(Font::initial_values()),
        match viewport.color_scheme {
            ColorScheme::Light => PrefersColorScheme::Light,
            ColorScheme::Dark => PrefersColorScheme::Dark,
        },
    )
}

// The boxed slab stays at a fixed address for the lifetime of all live nodes.
// Retain only empty storage, never nodes, styles, document IDs or resource handles.
#[cfg(feature = "headless-pdf")]
thread_local! {
    static SPARE_NODES: std::cell::Cell<Option<Box<Slab<Node>>>> = const { std::cell::Cell::new(None) };
}

#[cfg(feature = "headless-pdf")]
pub(crate) struct PrintNodes {
    storage: Box<Slab<Node>>,
}

#[cfg(feature = "headless-pdf")]
impl PrintNodes {
    fn new(estimate: usize) -> Self {
        // Reserve the bounded print estimate once. Staging a second large
        // slab after 8192 nodes strands the first allocation in an arena
        // alongside longer-lived style data on repeated cold-first jobs.
        let hint = estimate.min(131072);
        let spare = SPARE_NODES.try_with(|slot| slot.take()).ok().flatten();
        match spare {
            Some(nodes) if (hint..=hint.saturating_mul(2)).contains(&nodes.capacity()) => Self { storage: nodes },
            other => {
                drop(other);
                Self { storage: Box::new(Slab::with_capacity(hint)) }
            }
        }
    }
}

#[cfg(feature = "headless-pdf")]
impl std::ops::Deref for PrintNodes {
    type Target = Box<Slab<Node>>;
    fn deref(&self) -> &Self::Target { &self.storage }
}

#[cfg(feature = "headless-pdf")]
impl std::ops::DerefMut for PrintNodes {
    fn deref_mut(&mut self) -> &mut Self::Target { &mut self.storage }
}

#[cfg(feature = "headless-pdf")]
impl Drop for PrintNodes {
    fn drop(&mut self) {
        // A small document may have borrowed a larger slab. Only keep it
        // when this layout actually used enough nodes to justify reuse.
        if self.storage.len() < 512 || self.storage.capacity() > 8192 || std::thread::panicking() {
            return;
        }
        self.storage.clear();
        let _ = SPARE_NODES.try_with(|slot| slot.set(Some(std::mem::take(&mut self.storage))));
    }
}

impl BaseDocument {
    /// Terminal transition to print extraction. No subsequent layout may
    /// run on this document. Shared table contexts remain intact.
    #[cfg(feature = "headless-pdf")]
    pub fn finish_print_layout(&mut self) {
        for (_, node) in self.nodes.iter_mut() {
            node.cache.clear();
            if let Some(el) = node.element_data_mut()
                && let SpecialElementData::TableRoot(context) = &mut el.special_data
                && let Some(table) = Arc::get_mut(context)
            {
                table.finish_layout();
            }
        }
    }

    /// Supply intrinsic sizes for named print assets before the first layout.
    /// Do not replace images that the document loader already resolved.
    #[cfg(feature = "headless-pdf")]
    pub fn set_print_image_sizes(&mut self, dimensions: impl Fn(&str) -> Option<(u32, u32)>) {
        for (_, node) in self.nodes.iter_mut() {
            let Some(el) = node.element_data_mut() else { continue };
            if el.name.local != local_name!("img") {
                continue;
            }
            if !matches!(el.special_data, SpecialElementData::None)
                && !matches!(el.image_data(), Some(ImageData::None))
            {
                continue;
            }
            if let Some((width, height)) = el.attr(local_name!("src")).and_then(&dimensions)
                && width > 0 && height > 0
            {
                el.special_data = SpecialElementData::Image(Box::new(ImageData::Intrinsic {
                    width, height,
                }));
            }
        }
    }

    /// Create a new (empty) [`BaseDocument`] with the specified configuration
    pub fn new(config: DocumentConfig) -> Self {
        static ID_GENERATOR: AtomicUsize = AtomicUsize::new(1);

        let id = ID_GENERATOR.fetch_add(1, Ordering::SeqCst);

        let font_ctx = config.font_ctx.unwrap_or_else(|| {
            fn default_fonts() -> FontContext {
                let mut ctx = FontContext::default();
                ctx.collection
                    .register_fonts(Blob::new(Arc::new(crate::BULLET_FONT) as _), None);
                ctx
            }
            #[cfg(feature = "headless-pdf")]
            {
                // Share Fontique's lazy system catalog on this worker. Clone
                // the pristine context before registering any document faces.
                thread_local! {
                    static DEFAULT_FONTS: FontContext = default_fonts();
                }
                DEFAULT_FONTS.with(Clone::clone)
            }
            #[cfg(not(feature = "headless-pdf"))]
            default_fonts()
        });
        let font_ctx = Arc::new(Mutex::new(font_ctx));

        let viewport = config.viewport.unwrap_or_default();
        let device = make_device(&viewport, font_ctx.clone());
        let stylist = Stylist::new(device, QuirksMode::NoQuirks);
        let snapshots = SnapshotMap::new();
        #[cfg(feature = "headless-pdf")]
        let nodes = PrintNodes::new(config.initial_node_capacity);
        #[cfg(not(feature = "headless-pdf"))]
        let nodes = Box::new(Slab::with_capacity(config.initial_node_capacity));

        let nodes_to_id = HashMap::new();

        // Stylo preferences are process-wide. Rewriting all six under the
        // preferences write lock for every print margin stalls other readers.
        let enable_layout = || {
            style_config::set_bool("layout.flexbox.enabled", true);
            style_config::set_bool("layout.grid.enabled", true);
            style_config::set_bool("layout.legacy_layout", true);
            style_config::set_bool("layout.unimplemented", true);
            style_config::set_bool("layout.columns.enabled", true);
            style_config::set_bool("layout.writing-mode.enabled", true);
        };
        #[cfg(feature = "headless-pdf")]
        {
            static LAYOUT_PREFS: std::sync::Once = std::sync::Once::new();
            LAYOUT_PREFS.call_once(enable_layout);
        }
        #[cfg(not(feature = "headless-pdf"))]
        enable_layout();

        let base_url = config
            .base_url
            .and_then(|url| DocumentUrl::from_str(&url).ok())
            .unwrap_or_default();

        let net_provider = config
            .net_provider
            .unwrap_or_else(|| Arc::new(DummyNetProvider));
        let navigation_provider = config
            .navigation_provider
            .unwrap_or_else(|| Arc::new(DummyNavigationProvider));
        let shell_provider = config
            .shell_provider
            .unwrap_or_else(|| Arc::new(DummyShellProvider));
        let html_parser_provider = config
            .html_parser_provider
            .unwrap_or_else(|| Arc::new(DummyHtmlParserProvider));

        // The print worker builds sequential documents. Parse the built-in
        // sheet once per thread for a matching base URL. Inline print
        // sheets use a separate bounded store under the same lock lease.
        // A custom UA, overlapping lifetime or different URL uses a fresh lock.
        // A short-lived cover or margin layout must not evict its
        // still-live parent. Never hand an in-use lock to a second doc.
        let index = config.ua_stylesheets.is_none().then(|| {
            PRINT_UA.with_borrow(|slots| slots.iter().position(|slot|
                slot.as_ref().is_none_or(|entry| entry.lease.strong_count() == 0)))
        }).flatten();
        let lease = index.map(|_| Arc::new(()));
        // Only the fixed print URL may use process-wide built-ins. Author
        // styles and documents with a custom base keep their own lock.
        let shared_defaults = cfg!(feature = "headless-pdf") && config.reuse_print_styles
            && config.ua_stylesheets.is_none() && base_url.as_str() == "file:///";
        let cached = index.and_then(|i| PRINT_UA.with_borrow(|slots| {
            let ua = slots[i].as_ref()?;
            (ua.shared_defaults == shared_defaults && ua.url.as_str() == base_url.as_str())
                .then(|| (ua.lock.clone(), ua.plain.clone(), ua.full.clone(), ua.styles.clone()))
        }));
        let (guard, plain, full, styles) = match cached {
            Some((lock, plain, full, styles)) => (lock, Some(plain), full, styles),
            None => (SharedRwLock::new(), None, None, None),
        };
        let print_styles = (config.reuse_print_styles && lease.is_some())
            .then(|| styles.unwrap_or_else(|| Arc::new(Mutex::new(PrintStyles {
                nested: index == Some(1),
                ..Default::default()
            }))));
        let mut doc = Self {
            print_styles,
            #[cfg(all(feature = "headless-pdf", feature = "svg"))]
            svg_fonts: Default::default(),
            embedded_font_bytes: 0,
            print_inline_size: None,
            print_block_size: None,
            print_offset: (0.,0.),
            sheet_counters: None,
            table_limit_error: None,
            ua_lease: lease,
            plain_tables: false,
            compact_defaults: shared_defaults,
            id,
            ua_guard: if shared_defaults {
                static BUILTIN: std::sync::LazyLock<SharedRwLock> =
                    std::sync::LazyLock::new(SharedRwLock::new);
                BUILTIN.clone()
            } else {
                guard.clone()
            },
            guard,
            nodes,
            stylist,
            animations: DocumentAnimationSet::default(),
            snapshots,
            nodes_to_id,
            viewport,
            devtool_settings: DevtoolSettings::default(),
            viewport_scroll: crate::Point::ZERO,
            url: base_url,
            ua_stylesheets: Vec::new(),
            nodes_to_stylesheet: BTreeMap::new(),
            font_ctx,
            layout_ctx: SharedLayout::take(),

            hover_node_id: None,
            focus_node_id: None,
            active_node_id: None,
            mousedown_node_id: None,
            has_active_animations: false,
            has_canvas: false,
            created_any_node: false,
            deferred_construction_nodes: Vec::new(),
            controls_to_form: HashMap::new(),
            net_provider,
            navigation_provider,
            shell_provider,
            html_parser_provider,
        };

        // Initialise document with root Document node
        doc.create_node(NodeData::Document);
        doc.root_node_mut().flags.insert(NodeFlags::IS_IN_DOCUMENT);

        match config.ua_stylesheets {
            Some(stylesheets) => {
                for ss in &stylesheets {
                    doc.add_user_agent_stylesheet(ss);
                }
            }
            None => {
                let sheet = plain.unwrap_or_else(|| doc.default_sheet(false, shared_defaults));
                if let (Some(i), Some(lease)) = (index, doc.ua_lease.as_ref()) {
                    PRINT_UA.with_borrow_mut(|slot| {
                        slot[i] = Some(CachedUa {
                            shared_defaults,
                            url: doc.url.clone(),
                            lock: doc.guard.clone(),
                            plain: sheet.clone(),
                            full,
                            lease: Arc::downgrade(lease),
                            styles: doc.print_styles.clone(),
                        });
                    });
                }
                doc.plain_tables = true;
                doc.ua_stylesheets.push((DEFAULT_CSS.into(), sheet.clone()));
                doc.stylist.append_stylesheet(sheet, &doc.ua_guard.read());
            }
        }

        // Stylo data on the root node container is needed to render the node
        let stylo_element_data = StyloElementData {
            styles: ElementStyles {
                primary: Some(
                    ComputedValues::initial_values_with_font_override(Font::initial_values())
                        .to_arc(),
                ),
                ..Default::default()
            },
            ..Default::default()
        };
        *doc.root_node().stylo_element_data.borrow_mut() = Some(stylo_element_data);

        doc
    }

    /// Set the Document's networking provider
    pub fn set_net_provider(&mut self, net_provider: SharedProvider<Resource>) {
        self.net_provider = net_provider;
    }

    /// Set the Document's navigation provider
    pub fn set_navigation_provider(&mut self, navigation_provider: Arc<dyn NavigationProvider>) {
        self.navigation_provider = navigation_provider;
    }

    /// Set the Document's shell provider
    pub fn set_shell_provider(&mut self, shell_provider: Arc<dyn ShellProvider>) {
        self.shell_provider = shell_provider;
    }

    /// Set the Document's html parser provider
    pub fn set_html_parser_provider(&mut self, html_parser_provider: Arc<dyn HtmlParserProvider>) {
        self.html_parser_provider = html_parser_provider;
    }

    /// Set base url for resolving linked resources (stylesheets, images, fonts, etc)
    pub fn set_base_url(&mut self, url: &str) {
        self.url = DocumentUrl::from(Url::parse(url).unwrap());
    }

    pub fn guard(&self) -> &SharedRwLock {
        &self.guard
    }

    pub fn tree(&self) -> &Slab<Node> {
        &self.nodes
    }

    pub fn id(&self) -> usize {
        self.id
    }

    /// The one face that shows all ten figures in the style of a node, by
    /// the same selection and fallback as its text.
    pub fn figure_face(&mut self, node_id: usize) -> Option<parley::FontData> {
        const FIGURES: &str = "0123456789";
        let style = {
            let css = self.nodes.get(node_id)?.primary_styles()?;
            crate::stylo_to_parley::style(node_id, &css)
        };
        let mut fonts = self.font_ctx.lock().ok()?;
        let mut builder = self.layout_ctx.tree_builder(&mut fonts, self.viewport.scale(), true, &style);
        builder.push_text(FIGURES);
        let mut layout = parley::Layout::new();
        builder.build_into(&mut layout);
        layout.break_all_lines(None);
        let mut face: Option<parley::FontData> = None;
        let mut count = 0;
        for run in layout.lines().flat_map(|line| line.runs()) {
            let font = run.font();
            if face.as_ref().is_some_and(|f| f.data.id() != font.data.id() || f.index != font.index) {
                return None;
            }
            face.get_or_insert_with(|| font.clone());
            count += run.clusters().count();
        }
        face.filter(|_| count == FIGURES.len())
    }

    pub fn get_node(&self, node_id: usize) -> Option<&Node> {
        self.nodes.get(node_id)
    }

    pub fn get_node_mut(&mut self, node_id: usize) -> Option<&mut Node> {
        self.nodes.get_mut(node_id)
    }

    pub fn get_focussed_node_id(&self) -> Option<usize> {
        self.focus_node_id
            .or(self.try_root_element().map(|el| el.id))
    }

    pub fn mutate<'doc>(&'doc mut self) -> DocumentMutator<'doc> {
        DocumentMutator::new(self)
    }

    pub fn handle_dom_event<F: FnMut(DomEvent)>(
        &mut self,
        event: &mut DomEvent,
        dispatch_event: F,
    ) {
        handle_dom_event(self, event, dispatch_event)
    }

    pub fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    /// Find the label's bound input elements:
    /// the element id referenced by the "for" attribute of a given label element
    /// or the first input element which is nested in the label
    /// Note that although there should only be one bound element,
    /// we return all possibilities instead of just the first
    /// in order to allow the caller to decide which one is correct
    pub fn label_bound_input_element(&self, label_node_id: usize) -> Option<&Node> {
        let label_element = self.nodes[label_node_id].element_data()?;
        if let Some(target_element_dom_id) = label_element.attr(local_name!("for")) {
            TreeTraverser::new(self)
                .filter_map(|id| {
                    let node = self.get_node(id)?;
                    let element_data = node.element_data()?;
                    if element_data.name.local != local_name!("input") {
                        return None;
                    }
                    let id = element_data.id.as_ref()?;
                    if *id == *target_element_dom_id {
                        Some(node)
                    } else {
                        None
                    }
                })
                .next()
        } else {
            TreeTraverser::new_with_root(self, label_node_id)
                .filter_map(|child_id| {
                    let node = self.get_node(child_id)?;
                    let element_data = node.element_data()?;
                    if element_data.name.local == local_name!("input") {
                        Some(node)
                    } else {
                        None
                    }
                })
                .next()
        }
    }

    pub fn toggle_checkbox(el: &mut ElementData) -> bool {
        let Some(is_checked) = el.checkbox_input_checked_mut() else {
            return false;
        };
        *is_checked = !*is_checked;

        *is_checked
    }

    pub fn toggle_radio(&mut self, radio_set_name: String, target_radio_id: usize) {
        for i in 0..self.nodes.len() {
            let node = &mut self.nodes[i];
            if let Some(node_data) = node.data.downcast_element_mut() {
                if node_data.attr(local_name!("name")) == Some(&radio_set_name) {
                    let was_clicked = i == target_radio_id;
                    let Some(is_checked) = node_data.checkbox_input_checked_mut() else {
                        continue;
                    };
                    *is_checked = was_clicked;
                }
            }
        }
    }

    pub fn set_style_property(&mut self, node_id: usize, name: &str, value: &str) {
        self.nodes[node_id]
            .element_data_mut()
            .unwrap()
            .set_style_property(name, value, &self.guard, self.url.url_extra_data());
    }

    pub fn remove_style_property(&mut self, node_id: usize, name: &str) {
        self.nodes[node_id]
            .element_data_mut()
            .unwrap()
            .remove_style_property(name, &self.guard, self.url.url_extra_data());
    }

    pub fn root_node(&self) -> &Node {
        &self.nodes[0]
    }

    pub fn root_node_mut(&mut self) -> &mut Node {
        &mut self.nodes[0]
    }

    pub fn try_root_element(&self) -> Option<&Node> {
        TDocument::as_node(&self.root_node()).first_element_child()
    }

    pub fn root_element(&self) -> &Node {
        TDocument::as_node(&self.root_node())
            .first_element_child()
            .unwrap()
            .as_element()
            .unwrap()
    }

    pub fn create_node(&mut self, node_data: NodeData) -> usize {
        if self.compact_defaults && let NodeData::Element(el) = &node_data
            && needs_extended_defaults(&el.name.local)
        {
            self.restore_defaults(false);
        }
        let slab_ptr = self.nodes.as_mut() as *mut Slab<Node>;
        let guard = self.guard.clone();

        let entry = self.nodes.vacant_entry();
        let id = entry.key();
        entry.insert(Node::new(slab_ptr, id, guard, node_data));

        // Mark the new node as changed.
        self.created_any_node = true;
        id
    }

    /// Whether the document has been mutated
    pub fn has_changes(&self) -> bool {
        !self.created_any_node
    }

    pub fn create_text_node(&mut self, text: &str) -> usize {
        let content = text.to_string();
        let data = NodeData::Text(TextNodeData::new(content));
        self.create_node(data)
    }

    pub fn deep_clone_node(&mut self, node_id: usize) -> usize {
        // Load existing node
        let node = &self.nodes[node_id];
        let data = node.data.clone();
        let children = node.children.clone();

        // Create new node
        let new_node_id = self.create_node(data);

        // Recursively clone children
        let new_children: Vec<usize> = children
            .into_iter()
            .map(|child_id| self.deep_clone_node(child_id))
            .collect();
        for &child_id in &new_children {
            self.nodes[child_id].parent = Some(new_node_id);
        }
        self.nodes[new_node_id].children = new_children;

        new_node_id
    }

    pub(crate) fn remove_and_drop_pe(&mut self, node_id: usize) -> Option<Node> {
        fn remove_pe_ignoring_parent(doc: &mut BaseDocument, node_id: usize) -> Option<Node> {
            let mut node = doc.nodes.try_remove(node_id);
            if let Some(node) = &mut node {
                for &child in &node.children {
                    remove_pe_ignoring_parent(doc, child);
                }
            }
            node
        }

        let node = remove_pe_ignoring_parent(self, node_id);

        // Update child_idx values
        if let Some(parent_id) = node.as_ref().and_then(|node| node.parent) {
            let parent = &mut self.nodes[parent_id];
            parent.children.retain(|id| *id != node_id);
        }

        node
    }

    pub(crate) fn resolve_url(&self, raw: &str) -> url::Url {
        self.url.resolve_relative(raw).unwrap_or_else(|| {
            panic!(
                "to be able to resolve {raw} with the base_url: {:?}",
                *self.url
            )
        })
    }

    pub fn print_tree(&self) {
        crate::util::walk_tree(0, self.root_node());
    }

    pub fn print_subtree(&self, node_id: usize) {
        crate::util::walk_tree(0, &self.nodes[node_id]);
    }

    pub fn reload_resource_by_href(&mut self, href_to_reload: &str) {
        for &node_id in self.nodes_to_stylesheet.keys() {
            let node = &self.nodes[node_id];
            let Some(element) = node.element_data() else {
                continue;
            };

            if element.name.local == local_name!("link") {
                if let Some(href) = element.attr(local_name!("href")) {
                    // println!("Node {node_id} {href} {href_to_reload} {} {}", resolved_href.as_str(), resolved_href.as_str() == url_to_reload);
                    if href == href_to_reload {
                        let resolved_href = self.resolve_url(href);
                        self.net_provider.fetch(
                            self.id(),
                            Request::get(resolved_href.clone()),
                            Box::new(CssHandler {
                                node: node_id,
                                source_url: resolved_href,
                                guard: self.guard.clone(),
                                provider: self.net_provider.clone(),
                            }),
                        );
                    }
                }
            }
        }
    }

    pub fn process_style_element(&mut self, target_id: usize) {
        // Embedded styles normally have one raw text child. Borrow its
        // bytes for cache lookup, retaining concatenation for split nodes.
        let joined;
        let css = match self.nodes[target_id].children.as_slice() {
            [id] if self.nodes[*id].text_data().is_some() =>
                self.nodes[*id].text_data().unwrap().content.as_str(),
            _ => {
                joined = self.nodes[target_id].text_content();
                joined.as_str()
            }
        };
        // The scalar entity decoder examines every byte, including long
        // inline font sources. A sheet without an ampersand needs no decode.
        let css = if css.as_bytes().contains(&b'&') {
            html_escape::decode_html_entities(css)
        } else {
            std::borrow::Cow::Borrowed(css)
        };
        // Imports depend on the current document loader. Escaped names
        // may spell @import too. Keep both on the ordinary parsing path.
        let cache = self.print_styles.as_ref().filter(|_| {
            // Include short, generated rules in the synthetic margin
            // document. The existing entry and byte budgets still apply.
            (48..=160 * 1024).contains(&css.len()) && !css.contains('\\')
                && !css.match_indices('@').any(|(i, _)| css.as_bytes().get(i+1..i+7)
                    .is_some_and(|name| name.eq_ignore_ascii_case(b"import")))
        });
        let existing = cache.and_then(|c| c.lock().ok()?.lookup(&css, self.id));
        let sheet = if let Some(saved) = existing {
            DocumentStyleSheet(ServoArc::new(Stylesheet {
                contents: saved.0.contents.clone(),
                shared_lock: self.guard.clone(),
                media: ServoArc::new(self.guard.wrap(MediaList::empty())),
                disabled: false.into(),
            }))
        } else {
            let sheet = self.make_stylesheet(&css, Origin::Author);
            if let Some(cache) = cache && let Ok(mut entries) = cache.lock() {
                entries.remember(&css, &sheet, self.id);
            }
            sheet
        };
        self.add_stylesheet_for_node(sheet, target_id);
    }

    pub fn remove_user_agent_stylesheet(&mut self, contents: &str) {
        if let Some(index) = self.ua_stylesheets.iter().position(|(css, _)| css == contents) {
            let (_, sheet) = self.ua_stylesheets.remove(index);
            self.stylist.remove_stylesheet(sheet, &self.ua_guard.read());
        }
    }

    pub fn add_user_agent_stylesheet(&mut self, css: &str) {
        let sheet = self.make_stylesheet(css, Origin::UserAgent);
        match self.ua_stylesheets.iter_mut().find(|(old, _)| old == css) {
            Some(entry) => entry.1 = sheet.clone(),
            None => self.ua_stylesheets.push((css.to_owned().into(), sheet.clone())),
        }
        self.stylist.append_stylesheet(sheet, &self.ua_guard.read());
    }

    /// Bring in the rules of the built-in sheet that were left out if an
    /// attribute with this name can need them.
    pub(crate) fn style_table_attribute(&mut self, name: &markup5ever::QualName) {
        if !self.plain_tables
            || name.local != local_name!("rules") && &*name.local != "bordercolor"
        {
            return;
        }
        self.restore_defaults(true);
    }

    fn restore_defaults(&mut self, table_attributes: bool) {
        self.compact_defaults = false;
        self.plain_tables = !table_attributes;
        let Some(index) = self.ua_stylesheets.iter().position(|(css, _)| css == DEFAULT_CSS) else { return };
        // Slots of other documents and threads have a different lease.
        let own = |slot: &CachedUa| self.ua_lease.as_ref().is_some_and(|lease| {
            std::ptr::eq(slot.lease.as_ptr(), Arc::as_ptr(lease))
        });
        let full = if table_attributes {
            self.table_attribute_sheet(own)
        } else {
            self.default_sheet(false, true)
        };
        let plain = std::mem::replace(&mut self.ua_stylesheets[index].1, full.clone());
        let guard = self.ua_guard.read();
        self.stylist.insert_stylesheet_before(full, plain.clone(), &guard);
        self.stylist.remove_stylesheet(plain, &guard);
    }

    fn table_attribute_sheet(&self, own: impl Fn(&CachedUa) -> bool + Copy) -> DocumentStyleSheet {
        let cached = PRINT_UA.with_borrow(|slots| {
            slots.iter().flatten().find(|slot| own(slot)).and_then(|slot| slot.full.clone())
        });
        cached.unwrap_or_else(|| {
            let shared_defaults = PRINT_UA.with_borrow(|slots| {
                slots.iter().flatten().any(|slot| own(slot) && slot.shared_defaults)
            });
            let full = self.default_sheet(true, shared_defaults);
            PRINT_UA.with_borrow_mut(|slots| {
                if let Some(slot) = slots.iter_mut().flatten().find(|slot| own(slot)) {
                    slot.full = Some(full.clone());
                }
            });
            full
        })
    }

    fn default_sheet(&self, full: bool, shared: bool) -> DocumentStyleSheet {
        let css = if full { DEFAULT_CSS } else { plain_tables_css() };
        if !shared {
            return self.make_stylesheet(css, Origin::UserAgent);
        }
        // Never use the author lock or retain a document loader. These
        // two immutable sheets have no imports or paper-size rewrites.
        static PLAIN: std::sync::OnceLock<DocumentStyleSheet> = std::sync::OnceLock::new();
        static FULL: std::sync::OnceLock<DocumentStyleSheet> = std::sync::OnceLock::new();
        static COMPACT: std::sync::OnceLock<DocumentStyleSheet> = std::sync::OnceLock::new();
        let slot = if full { &FULL } else if self.compact_defaults { &COMPACT } else { &PLAIN };
        let css = if self.compact_defaults { print_defaults_css() } else { css };
        slot.get_or_init(|| {
            DocumentStyleSheet(ServoArc::new(Stylesheet::from_str(
                css,
                self.url.url_extra_data(),
                Origin::UserAgent,
                ServoArc::new(self.ua_guard.wrap(MediaList::empty())),
                self.ua_guard.clone(),
                None,
                None,
                QuirksMode::NoQuirks,
                AllowImportRules::No,
            )))
        }).clone()
    }

    pub fn make_stylesheet(&self, css: impl AsRef<str>, origin: Origin) -> DocumentStyleSheet {
        let css = synthesis_style_css(css.as_ref());
        #[cfg(feature = "headless-pdf")]
        let css = crate::print_media::resolve(self, &css);
        let lock = if origin == Origin::UserAgent { &self.ua_guard } else { &self.guard };
        let data = Stylesheet::from_str(
            &css,
            self.url.url_extra_data(),
            origin,
            ServoArc::new(lock.wrap(MediaList::empty())),
            lock.clone(),
            Some(&StylesheetLoader(self.id, self.net_provider.clone())),
            None,
            QuirksMode::NoQuirks,
            AllowImportRules::Yes,
        );

        DocumentStyleSheet(ServoArc::new(data))
    }

    pub fn upsert_stylesheet_for_node(&mut self, node_id: usize) {
        let raw_styles = self.nodes[node_id].text_content();
        let sheet = self.make_stylesheet(raw_styles, Origin::Author);
        self.add_stylesheet_for_node(sheet, node_id);
    }

    pub fn add_stylesheet_for_node(&mut self, stylesheet: DocumentStyleSheet, node_id: usize) {
        {
            use style::{font_face::{Source,ComputedFontStyleDescriptor}, stylesheets::{CssRule,StylesheetInDocument}};
            // Register only document-local, embedded SFNT sources. Never
            // mutate the renderer's pristine font context or load a URL.
            use parley::fontique::{Blob, FontInfoOverride};
            let guard = self.guard.read();
            for rule in stylesheet.0.rules(&guard).iter() {
                let CssRule::FontFace(face) = rule else {continue};
                let face = face.read_with(&guard);
                let (Some(family),Some(sources)) = (&face.family,&face.sources) else {continue};
                for source in &sources.0 {
                    let Source::Url(url) = source else {continue};
                    let src = url.url.as_str();
                    if src.len() > 22 * 1024 * 1024 {continue;}
                    let Some(bytes) = embedded_font_data(src) else {continue};
                    if bytes.len() > 16 * 1024 * 1024 || self.embedded_font_bytes + bytes.len() > 32 * 1024 * 1024
                        || !matches!(bytes.get(..4), Some(b"\x00\x01\x00\x00"|b"OTTO"|b"true")) {continue;}
                    let weight=face.weight.as_ref().map(|range|range.0.compute().value()).unwrap_or(400.);
                    let style=match face.style.as_ref().map(|style|style.compute()) {
                        Some(ComputedFontStyleDescriptor::Italic)=>parley::FontStyle::Italic,
                        Some(ComputedFontStyleDescriptor::Oblique(angle,_))=>parley::FontStyle::Oblique(Some(angle)),
                        None=>parley::FontStyle::Normal,
                    };
                    let len=bytes.len();
                    let bytes = Arc::new(bytes);
                    let registered = self.font_ctx.lock().unwrap().collection.register_fonts(
                        Blob::new(bytes.clone()), Some(FontInfoOverride {
                            family_name: Some(&family.name), weight:Some(parley::FontWeight::new(weight)), style:Some(style), ..Default::default()
                        }));
                    if !registered.is_empty() {
                        #[cfg(all(feature = "headless-pdf", feature = "svg"))]
                        self.svg_fonts.add_embedded(family.name.to_string(), bytes, weight, style);
                        self.embedded_font_bytes+=len;
                        break;
                    }
                }
            }
        }
        let old = self.nodes_to_stylesheet.insert(node_id, stylesheet.clone());

        if let Some(old) = old {
            self.stylist.remove_stylesheet(old, &self.guard.read())
        }

        // Store data on element
        let element = &mut self.nodes[node_id].element_data_mut().unwrap();
        element.special_data = SpecialElementData::Stylesheet(stylesheet.clone());

        // TODO: Nodes could potentially get reused so ordering by node_id might be wrong.
        let insertion_point = self
            .nodes_to_stylesheet
            .range((Bound::Excluded(node_id), Bound::Unbounded))
            .next()
            .map(|(_, sheet)| sheet);

        if let Some(insertion_point) = insertion_point {
            self.stylist.insert_stylesheet_before(
                stylesheet,
                insertion_point.clone(),
                &self.guard.read(),
            )
        } else {
            self.stylist
                .append_stylesheet(stylesheet, &self.guard.read())
        }
    }

    pub fn load_resource(&mut self, resource: Resource) {
        match resource {
            Resource::Css(node_id, css) => {
                self.add_stylesheet_for_node(css, node_id);
            }
            Resource::Image(node_id, kind, width, height, image_data) => {
                let node = self.get_node_mut(node_id).unwrap();

                match kind {
                    ImageType::Image => {
                        node.element_data_mut().unwrap().special_data =
                            SpecialElementData::Image(Box::new(ImageData::Raster(
                                RasterImageData::new(width, height, image_data),
                            )));

                        // Clear layout cache
                        node.cache.clear();
                        node.insert_damage(ALL_DAMAGE);
                    }
                    ImageType::Background(idx) => {
                        if let Some(Some(bg_image)) = node
                            .element_data_mut()
                            .and_then(|el| el.background_images.get_mut(idx))
                        {
                            bg_image.status = Status::Ok;
                            bg_image.image =
                                ImageData::Raster(RasterImageData::new(width, height, image_data))
                        }
                    }
                }
            }
            #[cfg(feature = "svg")]
            Resource::Svg(node_id, kind, tree) => {
                let node = self.get_node_mut(node_id).unwrap();

                match kind {
                    ImageType::Image => {
                        node.element_data_mut().unwrap().special_data =
                            SpecialElementData::Image(Box::new(ImageData::Svg(tree.into())));

                        // Clear layout cache
                        node.cache.clear();
                        node.insert_damage(ALL_DAMAGE);
                    }
                    ImageType::Background(idx) => {
                        if let Some(Some(bg_image)) = node
                            .element_data_mut()
                            .and_then(|el| el.background_images.get_mut(idx))
                        {
                            bg_image.status = Status::Ok;
                            bg_image.image = ImageData::Svg(tree.into());
                        }
                    }
                }
            }
            Resource::Font(bytes) => {
                let font = Blob::new(Arc::new(bytes));

                // TODO: Implement FontInfoOveride
                // TODO: Investigate eliminating double-box
                let mut font_ctx = self.font_ctx.lock().unwrap();
                font_ctx.collection.register_fonts(font.clone(), None);

                #[cfg(feature = "parallel-construct")]
                {
                    let doc_font_ctx = &*font_ctx;
                    rayon::broadcast(|_ctx| {
                        FONT_CTX.with_borrow_mut(|font_ctx| {
                            match font_ctx {
                                None => {
                                    println!(
                                        "Initialising FontContext for thread {:?}",
                                        std::thread::current().id()
                                    );
                                    *font_ctx = Some(Box::new(doc_font_ctx.clone()));
                                }
                                Some(font_ctx) => {
                                    font_ctx.collection.register_fonts(font.clone(), None);
                                }
                            };
                        })
                    });
                }
                drop(font_ctx);

                // TODO: see if we can only invalidate if resolved fonts may have changed
                self.invalidate_inline_contexts();
            }
            Resource::None => {
                // Do nothing
            }
            _ => {}
        }
    }

    pub fn snapshot_node(&mut self, node_id: usize) {
        let node = &mut self.nodes[node_id];
        let opaque_node_id = TNode::opaque(&&*node);
        node.has_snapshot = true;
        node.snapshot_handled
            .store(false, std::sync::atomic::Ordering::SeqCst);

        // TODO: handle invalidations other than hover
        if let Some(_existing_snapshot) = self.snapshots.get_mut(&opaque_node_id) {
            // Do nothing
            // TODO: update snapshot
        } else {
            let attrs: Option<Vec<_>> = node.attrs().map(|attrs| {
                attrs
                    .iter()
                    .map(|attr| {
                        let ident = AttrIdentifier {
                            local_name: GenericAtomIdent(attr.name.local.clone()),
                            name: GenericAtomIdent(attr.name.local.clone()),
                            namespace: GenericAtomIdent(attr.name.ns.clone()),
                            prefix: None,
                        };

                        let value = if attr.name.local == local_name!("id") {
                            AttrValue::Atom(Atom::from(&*attr.value))
                        } else if attr.name.local == local_name!("class") {
                            let classes = attr
                                .value
                                .split_ascii_whitespace()
                                .map(Atom::from)
                                .collect();
                            AttrValue::TokenList(attr.value.clone(), classes)
                        } else {
                            AttrValue::String(attr.value.clone())
                        };

                        (ident, value)
                    })
                    .collect()
            });

            let changed_attrs = attrs
                .as_ref()
                .map(|attrs| attrs.iter().map(|attr| attr.0.name.clone()).collect())
                .unwrap_or_default();

            self.snapshots.insert(
                opaque_node_id,
                ServoElementSnapshot {
                    state: Some(node.element_state),
                    attrs,
                    changed_attrs,
                    class_changed: true,
                    id_changed: true,
                    other_attributes_changed: true,
                },
            );
        }
    }

    pub fn snapshot_node_and(&mut self, node_id: usize, cb: impl FnOnce(&mut Node)) {
        self.snapshot_node(node_id);
        cb(&mut self.nodes[node_id]);
    }

    /// Use ordinary DOM counter scopes for pre-paginated print sheets.
    pub fn enable_sheet_counters(&mut self) {
        self.sheet_counters = Some(Box::default());
    }

    /// Restyle the tree and then relayout it
    pub fn resolve(&mut self, current_time_for_animations: f64) {
        if TDocument::as_node(&&self.nodes[0])
            .first_element_child()
            .is_none()
        {
            println!("No DOM - not resolving");
            return;
        }

        let root_node_id = self.root_element().id;
        debug_timer!(timer, feature = "log_phase_times");

        // we need to resolve stylist first since it will need to drive our layout bits
        self.resolve_stylist(current_time_for_animations);
        if self.sheet_counters.is_some() {
            self.collect_sheet_counters(root_node_id);
        }
        timer.record_time("style");

        // Propagate damage flags (from mutation and restyles) up and down the tree
        #[cfg(feature = "incremental")]
        self.propagate_damage_flags(root_node_id, RestyleDamage::empty());
        #[cfg(feature = "incremental")]
        timer.record_time("damage");

        // Fix up tree for layout (insert anonymous blocks as necessary, etc)
        self.resolve_layout_children();
        timer.record_time("construct");

        self.resolve_deferred_tasks();
        timer.record_time("pconstruct");

        // Merge stylo into taffy
        self.flush_styles_to_layout(root_node_id);
        timer.record_time("flush");

        // Next we resolve layout with the data resolved by stlist
        self.resolve_layout();
        timer.record_time("layout");

        // Clear all damage
        #[cfg(feature = "incremental")]
        {
            for (_, node) in self.nodes.iter_mut() {
                node.clear_damage_mut();
            }
            timer.record_time("c_damage");
        }

        timer.print_times("Resolve: ");
    }

    // Takes (x, y) co-ordinates (relative to the )
    pub fn hit(&self, x: f32, y: f32) -> Option<HitResult> {
        if TDocument::as_node(&&self.nodes[0])
            .first_element_child()
            .is_none()
        {
            println!("No DOM - not resolving");
            return None;
        }

        self.root_element().hit(x, y)
    }

    pub fn focus_next_node(&mut self) -> Option<usize> {
        let focussed_node_id = self.get_focussed_node_id()?;
        let id = self.next_node(&self.nodes[focussed_node_id], |node| node.is_focussable())?;
        self.set_focus_to(id);
        Some(id)
    }

    /// Clear the focussed node
    pub fn clear_focus(&mut self) {
        if let Some(id) = self.focus_node_id {
            self.snapshot_node_and(id, |node| node.blur());
            self.focus_node_id = None;
        }
    }

    pub fn set_mousedown_node_id(&mut self, node_id: Option<usize>) {
        self.mousedown_node_id = node_id;
    }
    pub fn set_focus_to(&mut self, focus_node_id: usize) -> bool {
        if Some(focus_node_id) == self.focus_node_id {
            return false;
        }

        #[cfg(feature = "tracing")]
        tracing::info!("Focussed node {focus_node_id}");

        // Remove focus from the old node
        if let Some(id) = self.focus_node_id {
            self.snapshot_node_and(id, |node| node.blur());
        }

        // Focus the new node
        self.snapshot_node_and(focus_node_id, |node| node.focus());

        self.focus_node_id = Some(focus_node_id);

        true
    }

    pub fn active_node(&mut self) -> bool {
        let Some(hover_node_id) = self.get_hover_node_id() else {
            return false;
        };

        if let Some(active_node_id) = self.active_node_id {
            if active_node_id == hover_node_id {
                return true;
            }
            self.unactive_node();
        }

        let active_node_id = Some(hover_node_id);

        let node_path = self.maybe_node_layout_ancestors(active_node_id);
        for &id in node_path.iter() {
            self.snapshot_node_and(id, |node| node.active());
        }

        self.active_node_id = active_node_id;

        true
    }

    pub fn unactive_node(&mut self) -> bool {
        let Some(active_node_id) = self.active_node_id.take() else {
            return false;
        };

        let node_path = self.maybe_node_layout_ancestors(Some(active_node_id));
        for &id in node_path.iter() {
            self.snapshot_node_and(id, |node| node.unactive());
        }

        true
    }

    pub fn set_hover_to(&mut self, x: f32, y: f32) -> bool {
        let hit = self.hit(x, y);
        let hover_node_id = hit.map(|hit| hit.node_id);

        // Return early if the new node is the same as the already-hovered node
        if hover_node_id == self.hover_node_id {
            return false;
        }

        let old_node_path = self.maybe_node_layout_ancestors(self.hover_node_id);
        let new_node_path = self.maybe_node_layout_ancestors(hover_node_id);
        let same_count = old_node_path
            .iter()
            .zip(&new_node_path)
            .take_while(|(o, n)| o == n)
            .count();
        for &id in old_node_path.iter().skip(same_count) {
            self.snapshot_node_and(id, |node| node.unhover());
        }
        for &id in new_node_path.iter().skip(same_count) {
            self.snapshot_node_and(id, |node| node.hover());
        }

        self.hover_node_id = hover_node_id;

        // Update the cursor
        let cursor = self.get_cursor().unwrap_or_default();
        self.shell_provider.set_cursor(cursor);

        // Request redraw
        self.shell_provider.request_redraw();

        true
    }

    pub fn get_hover_node_id(&self) -> Option<usize> {
        self.hover_node_id
    }

    pub fn set_viewport(&mut self, viewport: Viewport) {
        let scale_has_changed = viewport.scale_f64() != self.viewport.scale_f64();
        self.viewport = viewport;
        self.set_stylist_device(make_device(&self.viewport, self.font_ctx.clone()));
        self.scroll_viewport_by(0.0, 0.0); // Clamp scroll offset

        if scale_has_changed {
            self.invalidate_inline_contexts();
        }
    }

    pub fn viewport(&self) -> &Viewport {
        &self.viewport
    }

    pub fn viewport_mut(&mut self) -> ViewportMut<'_> {
        ViewportMut::new(self)
    }

    pub fn zoom_by(&mut self, increment: f32) {
        *self.viewport.zoom_mut() += increment;
        self.set_viewport(self.viewport.clone());
    }

    pub fn zoom_to(&mut self, zoom: f32) {
        *self.viewport.zoom_mut() = zoom;
        self.set_viewport(self.viewport.clone());
    }

    pub fn get_viewport(&self) -> Viewport {
        self.viewport.clone()
    }

    pub fn devtools(&self) -> &DevtoolSettings {
        &self.devtool_settings
    }

    pub fn devtools_mut(&mut self) -> &mut DevtoolSettings {
        &mut self.devtool_settings
    }

    pub fn is_animating(&self) -> bool {
        self.has_canvas | self.has_active_animations
    }

    /// Update the device and reset the stylist to process the new size
    pub fn set_stylist_device(&mut self, device: Device) {
        let origins = {
            let guard = &self.guard;
            let guards = StylesheetGuards {
                author: &guard.read(),
                ua_or_user: &self.ua_guard.read(),
            };
            self.stylist.set_device(device, &guards)
        };
        self.stylist.force_stylesheet_origins_dirty(origins);
    }

    pub fn stylist_device(&mut self) -> &Device {
        self.stylist.device()
    }

    /// Ensure that the layout_children field is populated for all nodes
    pub fn resolve_layout_children(&mut self) {
        resolve_layout_children_recursive(self, self.root_node().id);

        fn resolve_layout_children_recursive(doc: &mut BaseDocument, node_id: usize) {
            let mut damage = doc.nodes[node_id].damage().unwrap_or(ALL_DAMAGE);
            let _flags = doc.nodes[node_id].flags;

            if NON_INCREMENTAL || damage.intersects(CONSTRUCT_FC | CONSTRUCT_BOX) {
                //} || flags.contains(NodeFlags::IS_INLINE_ROOT) {
                let mut layout_children = Vec::new();
                let mut anonymous_block: Option<usize> = None;
                collect_layout_children(doc, node_id, &mut layout_children, &mut anonymous_block);

                // Recurse into newly collected layout children
                for child_id in layout_children.iter().copied() {
                    resolve_layout_children_recursive(doc, child_id);
                    doc.nodes[child_id].layout_parent.set(Some(node_id));
                    if let Some(data) = doc.nodes[child_id].stylo_element_data.get_mut() {
                        data.damage
                            .remove(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
                    }
                }

                // PDF paints from fragment geometry and does not hit-test.
                #[cfg(feature = "headless-pdf")]
                { *doc.nodes[node_id].layout_children.borrow_mut() = Some(layout_children); }
                #[cfg(not(feature = "headless-pdf"))]
                {
                    *doc.nodes[node_id].layout_children.borrow_mut() = Some(layout_children.clone());
                    *doc.nodes[node_id].paint_children.borrow_mut() = Some(layout_children);
                }

                damage.remove(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
                // damage.insert(RestyleDamage::RELAYOUT | RestyleDamage::REPAINT);
            } else {
                //if damage.contains(CONSTRUCT_DESCENDENT) {
                let layout_children = doc.nodes[node_id].layout_children.borrow_mut().take();
                if let Some(layout_children) = layout_children {
                    // Recurse into previously computed layout children
                    for child_id in layout_children.iter().copied() {
                        resolve_layout_children_recursive(doc, child_id);
                        doc.nodes[child_id].layout_parent.set(Some(node_id));
                    }

                    *doc.nodes[node_id].layout_children.borrow_mut() = Some(layout_children);
                }

                // damage.remove(CONSTRUCT_DESCENDENT);
                // damage.insert(RestyleDamage::RELAYOUT | RestyleDamage::REPAINT);
            }

            doc.nodes[node_id].set_damage(damage);
        }
    }

    pub fn resolve_deferred_tasks(&mut self) {
        let mut deferred_construction_nodes = std::mem::take(&mut self.deferred_construction_nodes);

        // Deduplicate deferred tasks by node_id to avoid redundant work
        deferred_construction_nodes.sort_unstable_by_key(|task| task.node_id);
        deferred_construction_nodes.dedup_by_key(|task| task.node_id);

        #[cfg(feature = "parallel-construct")]
        let iter = deferred_construction_nodes.into_par_iter();
        #[cfg(not(feature = "parallel-construct"))]
        let iter = deferred_construction_nodes.into_iter();

        // Scope shaping reuse to one resolve, one set of fonts and one scale.
        #[cfg(not(feature = "parallel-construct"))]
        let mut plain = (iter.len() > 1).then(crate::layout::construct::PlainRuns::default);
        #[cfg(not(feature = "parallel-construct"))]
        if (32..=1024).contains(&iter.len()) && let Some(cache) = &mut plain {
            cache.prepare(iter.as_slice().iter().filter_map(|task| {
                let [child] = self.nodes[task.node_id].children.as_slice() else { return None };
                Some(self.nodes[*child].text_data()?.content.as_str())
            }));
        }
        let results: Vec<ConstructionTaskResult> = iter
            .map(|task: ConstructionTask| match task.data {
                ConstructionTaskData::InlineLayout(mut layout) => {
                    #[cfg(feature = "parallel-construct")]
                    let mut layout_ctx = LAYOUT_CTX
                        .take()
                        .unwrap_or_else(|| Box::new(LayoutContext::new()));
                    #[cfg(feature = "parallel-construct")]
                    let layout_ctx_mut = &mut layout_ctx;

                    #[cfg(feature = "parallel-construct")]
                    let mut font_ctx = FONT_CTX
                        .take()
                        .unwrap_or_else(|| Box::new(self.font_ctx.lock().unwrap().clone()));
                    #[cfg(feature = "parallel-construct")]
                    let font_ctx_mut = &mut font_ctx;

                    #[cfg(not(feature = "parallel-construct"))]
                    let layout_ctx_mut = &mut self.layout_ctx;
                    #[cfg(not(feature = "parallel-construct"))]
                    let font_ctx_mut = &mut *self.font_ctx.lock().unwrap();

                    layout.content_widths = None;
                    build_inline_layout_into(
                        &self.nodes,
                        layout_ctx_mut,
                        font_ctx_mut,
                        &mut layout,
                        self.viewport.scale(),
                        task.node_id,
                        #[cfg(not(feature = "parallel-construct"))]
                        plain.as_mut(),
                        #[cfg(feature = "parallel-construct")]
                        None,
                        false,
                        self.sheet_counters.as_deref(),
                    );

                    #[cfg(feature = "parallel-construct")]
                    {
                        LAYOUT_CTX.set(Some(layout_ctx));
                        FONT_CTX.set(Some(font_ctx));
                    }

                    // If layout doesn't contain any inline boxes, then it is safe to populate the content_widths
                    // cache during this parallelized stage.
                    // if layout.layout.inline_boxes().is_empty() {
                    //     layout.content_widths();
                    // }

                    ConstructionTaskResult {
                        node_id: task.node_id,
                        data: ConstructionTaskResultData::InlineLayout(layout),
                    }
                }
            })
            .collect();

        for result in results {
            match result.data {
                ConstructionTaskResultData::InlineLayout(layout) => {
                    self.nodes[result.node_id].cache.clear();
                    self.nodes[result.node_id]
                        .element_data_mut()
                        .unwrap()
                        .inline_layout_data = Some(layout);
                }
            }
        }

        self.deferred_construction_nodes.clear();
    }

    /// Replace generated text in place after layout, for example `Page 1 of 1`
    /// by `Page 1 of 3`. Each entry holds the originating node, whether it is
    /// `::before`, the text now laid out and its replacement.
    ///
    /// Returns `false`, with the document unchanged, unless every replacement
    /// exchanges digits only and the reshaped lines have exactly the geometry
    /// of the finished ones. No other box can have moved in that case, so the
    /// caller can skip the second layout.
    pub fn replace_generated_digits(&mut self, entries: &[(usize, bool, String, String)]) -> bool {
        // (text node, inline root, digits exchanged, entry)
        let mut edits = Vec::new();
        for (i, (id, before, old, new)) in entries.iter().enumerate() {
            // Two rules for one pseudo-element leave the choice to the cascade.
            if i > 0 && entries[i - 1].0 == *id && entries[i - 1].1 == *before {
                return false;
            }
            if old == new {
                continue;
            }
            let Some(count) = exchanged_digits(old, new) else { return false };
            let Some(node) = self.nodes.get(*id) else { return false };
            // An element without a box has no generated box either.
            let Some(pseudo) = (if *before { node.before } else { node.after }) else { continue };
            let [text] = self.nodes[pseudo].children.as_slice() else { return false };
            if self.nodes[*text].text_data().is_none_or(|t| t.content != *old) {
                return false;
            }
            let mut root = pseudo;
            while !self.nodes[root].flags.is_inline_root() {
                let node = &self.nodes[root];
                let Some(parent) = node.layout_parent.get().or(node.parent) else { return false };
                root = parent;
            }
            edits.push((*text, root, count, i));
        }
        let write = |nodes: &mut Slab<Node>, edits: &[(usize, usize, usize, usize)], undo: bool| {
            for &(text, _, _, i) in edits {
                let content = &mut nodes[text].text_data_mut().unwrap().content;
                content.clear();
                content.push_str(if undo { &entries[i].2 } else { &entries[i].3 });
            }
        };
        write(&mut self.nodes, &edits, false);
        let mut ready: Vec<(usize, TextLayout)> = Vec::new();
        let scale = self.viewport.scale();
        let settled = edits.iter().all(|&(_, root, ..)| {
            if ready.iter().any(|(id, _)| *id == root) {
                return true;
            }
            let Some(old) = self.nodes[root].element_data().and_then(|e| e.inline_layout_data.as_ref()) else {
                return false;
            };
            let mut next = TextLayout::new();
            build_inline_layout_into(
                &self.nodes, &mut self.layout_ctx, &mut self.font_ctx.lock().unwrap(),
                &mut next, scale, root, None, true, self.sheet_counters.as_deref(),
            );
            // The count proves that this root holds every edit made for it.
            let expected = edits.iter().filter(|e| e.1 == root).map(|e| e.2).sum::<usize>();
            let same = exchanged_digits(&old.text, &next.text) == Some(expected)
                && old.layout.differs_only_in_digits(&next.layout);
            if same {
                ready.push((root, next));
            }
            same
        });
        if !settled {
            write(&mut self.nodes, &edits, true);
            return false;
        }
        for (root, next) in ready {
            let old = self.nodes[root].element_data_mut().unwrap().inline_layout_data.as_mut().unwrap();
            old.text = next.text;
            old.layout.adopt_digits(next.layout);
        }
        true
    }

    /// Preserve the physical content width through Taffy. Do not change
    /// the viewport used by media queries or the device scale.
    pub fn set_print_inline_size(&mut self, width: f32) {
        self.font_ctx.lock().unwrap().collection.web_fallback = true;
        self.print_inline_size = (width.is_finite() && width > 0.).then_some(width);
    }

    /// Walk the nodes now that they're properly styled and transfer their styles to the taffy style system
    ///
    /// TODO: update taffy to use an associated type instead of slab key
    /// TODO: update taffy to support traited styles so we don't even need to rely on taffy for storage
    pub fn resolve_layout(&mut self) {
        let size = self.stylist.device().au_viewport_size();

        let available_space = taffy::Size {
            width: AvailableSpace::Definite(self.print_inline_size.unwrap_or_else(||size.width.to_f32_px())),
            height: AvailableSpace::Definite(self.print_block_size.unwrap_or_else(|| size.height.to_f32_px())),
        };

        let root_element_id = taffy::NodeId::from(self.root_element().id);

        // println!("\n\nRESOLVE LAYOUT\n===========\n");

        taffy::compute_root_layout(self, root_element_id, available_space);
        let (x,y) = self.print_offset;
        taffy::round_layout_at(self, root_element_id,x,y);
        #[cfg(all(feature = "headless-pdf", feature = "svg"))]
        self.resolve_svg_viewports();

        // println!("\n\n");
        // taffy::print_tree(self, root_node_id)
    }

    pub fn get_cursor(&self) -> Option<CursorIcon> {
        // todo: cache this on the node itself
        let node = &self.nodes[self.get_hover_node_id()?];

        let style = node.primary_styles()?;
        let keyword = stylo_to_cursor_icon(style.clone_cursor().keyword);

        // Return cursor from style if it is non-auto
        if keyword != CursorIcon::Default {
            return Some(keyword);
        }

        // Return text cursor for text nodes and text inputs
        if node.is_text_node()
            || node
                .element_data()
                .is_some_and(|e| e.text_input_data().is_some())
        {
            return Some(CursorIcon::Text);
        }

        // Use "pointer" cursor if any ancestor is a link
        let mut maybe_node = Some(node);
        while let Some(node) = maybe_node {
            if node.is_link() {
                return Some(CursorIcon::Pointer);
            }

            maybe_node = node.layout_parent.get().map(|node_id| node.with(node_id));
        }

        // Else fallback to default cursor
        Some(CursorIcon::Default)
    }

    pub fn scroll_node_by(&mut self, node_id: usize, x: f64, y: f64) {
        self.scroll_node_by_has_changed(node_id, x, y);
    }

    /// Scroll a node by given x and y
    /// Will bubble scrolling up to parent node once it can no longer scroll further
    /// If we're already at the root node, bubbles scrolling up to the viewport
    pub fn scroll_node_by_has_changed(&mut self, node_id: usize, x: f64, y: f64) -> bool {
        let Some(node) = self.nodes.get_mut(node_id) else {
            return false;
        };

        let is_html_or_body = node.data.downcast_element().is_some_and(|e| {
            let tag = &e.name.local;
            tag == "html" || tag == "body"
        });

        let (can_x_scroll, can_y_scroll) = node
            .primary_styles()
            .map(|styles| {
                (
                    matches!(styles.clone_overflow_x(), Overflow::Scroll | Overflow::Auto),
                    matches!(styles.clone_overflow_y(), Overflow::Scroll | Overflow::Auto)
                        || (styles.clone_overflow_y() == Overflow::Visible && is_html_or_body),
                )
            })
            .unwrap_or((false, false));

        let initial = node.scroll_offset;
        let new_x = node.scroll_offset.x - x;
        let new_y = node.scroll_offset.y - y;

        let mut bubble_x = 0.0;
        let mut bubble_y = 0.0;

        let scroll_width = node.final_layout.scroll_width() as f64;
        let scroll_height = node.final_layout.scroll_height() as f64;

        // If we're past our scroll bounds, transfer remainder of scrolling to parent/viewport
        if !can_x_scroll {
            bubble_x = x
        } else if new_x < 0.0 {
            bubble_x = -new_x;
            node.scroll_offset.x = 0.0;
        } else if new_x > scroll_width {
            bubble_x = scroll_width - new_x;
            node.scroll_offset.x = scroll_width;
        } else {
            node.scroll_offset.x = new_x;
        }

        if !can_y_scroll {
            bubble_y = y
        } else if new_y < 0.0 {
            bubble_y = -new_y;
            node.scroll_offset.y = 0.0;
        } else if new_y > scroll_height {
            bubble_y = scroll_height - new_y;
            node.scroll_offset.y = scroll_height;
        } else {
            node.scroll_offset.y = new_y;
        }

        let has_changed = node.scroll_offset != initial;

        if bubble_x != 0.0 || bubble_y != 0.0 {
            if let Some(parent) = node.parent {
                return self.scroll_node_by_has_changed(parent, bubble_x, bubble_y) | has_changed;
            } else {
                return self.scroll_viewport_by_has_changed(bubble_x, bubble_y) | has_changed;
            }
        }

        has_changed
    }

    pub fn scroll_viewport_by(&mut self, x: f64, y: f64) {
        self.scroll_viewport_by_has_changed(x, y);
    }

    /// Scroll the viewport by the given values
    pub fn scroll_viewport_by_has_changed(&mut self, x: f64, y: f64) -> bool {
        let content_size = self.root_element().final_layout.size;
        let new_scroll = (self.viewport_scroll.x - x, self.viewport_scroll.y - y);
        let window_width = self.viewport.window_size.0 as f64 / self.viewport.scale() as f64;
        let window_height = self.viewport.window_size.1 as f64 / self.viewport.scale() as f64;

        let initial = self.viewport_scroll;
        self.viewport_scroll.x = f64::max(
            0.0,
            f64::min(new_scroll.0, content_size.width as f64 - window_width),
        );
        self.viewport_scroll.y = f64::max(
            0.0,
            f64::min(new_scroll.1, content_size.height as f64 - window_height),
        );

        self.viewport_scroll != initial
    }

    pub fn viewport_scroll(&self) -> crate::Point<f64> {
        self.viewport_scroll
    }

    pub fn set_viewport_scroll(&mut self, scroll: crate::Point<f64>) {
        self.viewport_scroll = scroll;
    }

    pub fn find_title_node(&self) -> Option<&Node> {
        TreeTraverser::new(self)
            .find(|node_id| {
                self.nodes[*node_id]
                    .data
                    .is_element_with_tag_name(&local_name!("title"))
            })
            .map(|node_id| &self.nodes[node_id])
    }

    pub(crate) fn compute_has_canvas(&self) -> bool {
        TreeTraverser::new(self).any(|node_id| {
            let node = &self.nodes[node_id];
            let Some(element) = node.element_data() else {
                return false;
            };
            if element.name.local == local_name!("canvas") && element.has_attr(local_name!("src")) {
                return true;
            }

            false
        })
    }
}

impl AsRef<BaseDocument> for BaseDocument {
    fn as_ref(&self) -> &BaseDocument {
        self
    }
}

impl AsMut<BaseDocument> for BaseDocument {
    fn as_mut(&mut self) -> &mut BaseDocument {
        self
    }
}

// A canonical base64 body can be decoded directly into one allocation.
// Keep URL-standard decoding for percent escapes, whitespace and fragments.
fn embedded_font_data(src: &str) -> Option<Vec<u8>> {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    let data = data_url::DataUrl::process(src).ok()?;
    if let Some((header, encoded)) = src.split_once(',')
        && header.as_bytes().last_chunk::<7>().is_some_and(|v| v.eq_ignore_ascii_case(b";base64"))
        && let Ok(bytes) = STANDARD.decode(encoded)
    {
        return Some(bytes);
    }
    data.decode_to_vec().ok().map(|(bytes, _)| bytes)
}

// Servo Stylo does not expose Gecko's font-synthesis-style longhand.
// Carry its inherited switch through the normal cascade. Only rewrite
// property tokens, including those in supports tests, never strings/URLs.
pub(crate) fn synthesis_style_css(css: &str) -> std::borrow::Cow<'_,str> {
    use cssparser::{Parser,ParserInput,Token};
    const NAME: &str = "font-synthesis-style";
    // Chrome 159's PDF backend uses sRGB shadings even for explicit
    // Oklab linear gradients. This Stylo build gates the syntax. Remove
    // only a recognized interpolation clause in a gradient's prelude.
    if !css.match_indices('-').any(|(i,_)|
        css.as_bytes().get(i..i+16).is_some_and(|s|s.eq_ignore_ascii_case(b"-synthesis-style"))
        || css.as_bytes().get(i..i+10).is_some_and(|s|s.eq_ignore_ascii_case(b"-gradient(")))
    { return css.into(); }
    fn walk(p:&mut Parser<'_, '_>, edits:&mut Vec<(usize,usize,&'static str)>, depth:usize, mut linear:bool) {
        if depth>96 {return;}
        let mut start=true;
        loop {
            let a=p.position().byte_index();
            let Ok(token)=p.next_including_whitespace_and_comments() else {break};
            match token {
                Token::WhiteSpace(_) | Token::Comment(_) => continue,
                Token::Semicolon => {start=true;continue;}
                Token::Comma => linear = false,
                Token::Ident(name) if linear && name.eq_ignore_ascii_case("in") => {
                    let save = p.state();
                    if p.expect_ident().is_ok_and(|v| v.eq_ignore_ascii_case("oklab")
                        || v.eq_ignore_ascii_case("srgb")) {
                        edits.push((a, p.position().byte_index(), " "));
                        linear = false;
                    } else { p.reset(&save); }
                }
                Token::Ident(name) if start && name.eq_ignore_ascii_case(NAME) => {
                    let b = p.position().byte_index();
                    let save=p.state();
                    if p.expect_colon().is_ok() && p.expect_ident().is_ok_and(|v|
                        ["auto","none","inherit","initial","unset","revert","revert-layer"].iter().any(|k|v.eq_ignore_ascii_case(k)))
                        && matches!(p.next(),Ok(Token::Semicolon|Token::Delim('!')) | Err(_)) {
                        edits.push((a,b,"--foliwarp-font-synthesis-style"));
                    }
                    p.reset(&save);
                }
                Token::CurlyBracketBlock | Token::ParenthesisBlock | Token::Function(_) => {
                    let curly=matches!(token,Token::CurlyBracketBlock);
                    let gradient = matches!(token,Token::Function(f) if f.eq_ignore_ascii_case("linear-gradient")
                        || f.eq_ignore_ascii_case("repeating-linear-gradient"));
                    let _:Result<(),cssparser::ParseError<'_,()>>=p.parse_nested_block(|q| {
                        walk(q,edits,depth+1,gradient); Ok(())
                    });
                    start=curly;
                    continue;
                }
                _=>{}
            }
            start=false;
        }
    }
    let mut edits=Vec::new();
    walk(&mut Parser::new(&mut ParserInput::new(css)),&mut edits,0,false);
    if edits.is_empty(){return css.into();}
    let mut out=String::with_capacity(css.len()+edits.len()*12);
    let mut last=0;
    for (a,b,replacement) in edits {
        out.push_str(&css[last..a]);
        out.push_str(replacement);
        last=b;
    }
    out.push_str(&css[last..]);
    out.into()
}

/// The number of digits exchanged, if nothing else differs.
pub(crate) fn exchanged_digits(old: &str, new: &str) -> Option<usize> {
    if old.len() != new.len() {
        return None;
    }
    let mut count = 0;
    for (a, b) in old.bytes().zip(new.bytes()) {
        if a != b {
            if !a.is_ascii_digit() || !b.is_ascii_digit() {
                return None;
            }
            count += 1;
        }
    }
    Some(count)
}

#[cfg(test)]
mod table_attribute_tests {
    use super::*;
    use crate::{Attribute, qual_name};

    #[cfg(feature = "headless-pdf")]
    #[test]
    fn print_defaults_restore_before_styling_and_do_not_leak() {
        let build = || BaseDocument::new(DocumentConfig {
            base_url: Some("file:///".to_owned()),
            reuse_print_styles: true,
            ..Default::default()
        });
        assert!(print_defaults_css().len() < plain_tables_css().len());
        for tag in ["input", "button", "select", "textarea", "li", "ul", "ol",
                    "dir", "menu", "dl", "dialog", "marquee", "rb", "rtc", "rt", "ruby"] {
            let mut doc = build();
            doc.mutate().create_element(qual_name!("div", html), vec![]);
            assert!(doc.compact_defaults);
            let mut name = qual_name!("div", html);
            name.local = tag.into();
            doc.mutate().create_element(name, vec![]);
            assert!(!doc.compact_defaults && doc.plain_tables);
            assert!(ServoArc::ptr_eq(&doc.ua_stylesheets[0].1.0, &doc.default_sheet(false, true).0));
            doc.style_table_attribute(&qual_name!("rules", html));
            assert!(!doc.plain_tables);
            assert!(ServoArc::ptr_eq(&doc.ua_stylesheets[0].1.0, &doc.default_sheet(true, true).0));
        }
        let mut doc = build();
        doc.style_table_attribute(&qual_name!("rules", html));
        doc.mutate().create_element(qual_name!("input", html), vec![]);
        assert!(!doc.compact_defaults && !doc.plain_tables);
    }

    #[cfg(feature = "headless-pdf")]
    #[test]
    fn only_print_defaults_are_shared_across_workers() {
        let build = |url: &str| BaseDocument::new(DocumentConfig {
            base_url: Some(url.to_owned()),
            reuse_print_styles: true,
            ..Default::default()
        });
        let doc = build("file:///");
        for css in [plain_tables_css(), DEFAULT_CSS] {
            assert!(!css.contains("@import"));
            assert_eq!(synthesis_style_css(css), css);
            assert_eq!(crate::print_media::resolve(&doc, css), css);
        }
        let other = std::thread::spawn(move || {
            let doc = build("file:///");
            doc.ua_stylesheets[0].1.clone()
        }).join().unwrap();
        assert!(ServoArc::ptr_eq(&doc.ua_stylesheets[0].1.0, &other.0));
        let custom = build("file:///other/");
        assert!(!ServoArc::ptr_eq(&custom.ua_stylesheets[0].1.0, &other.0));
    }

    #[test]
    fn plain_sheet_lacks_table_attributes_only() {
        let css = plain_tables_css();
        assert!(!css.contains("[rules]>") && !css.contains("[rules=\"all\"]") && !css.contains("[bordercolor]"));
        assert_eq!(css.matches('{').count(), css.matches('}').count());
        let kept: std::collections::HashSet<_> = css.lines().collect();
        let selectors = DEFAULT_CSS.lines().filter(|l| !kept.contains(l) && (l.ends_with(',') || l.ends_with('{')));
        for line in selectors {
            assert!(line.starts_with("table[rules]") || line.starts_with("table[bordercolor]"), "{line}");
        }
    }

    #[test]
    fn a_table_attribute_brings_in_the_full_sheet() {
        let sheet = |attr: Option<QualNameOf>| {
            let mut doc = BaseDocument::new(DocumentConfig::default());
            if let Some(name) = attr {
                let attrs = vec![Attribute { name, value: "all".into() }];
                doc.mutate().create_element(qual_name!("table", html), attrs);
            }
            assert_eq!(doc.ua_stylesheets.len(), 1);
            (doc.plain_tables, doc.ua_stylesheets[0].1.clone())
        };
        type QualNameOf = markup5ever::QualName;
        let same = |a: &DocumentStyleSheet, b: &DocumentStyleSheet| ServoArc::ptr_eq(&a.0, &b.0);
        let (plain, first) = sheet(None);
        assert!(plain);
        assert!(sheet(Some(qual_name!("border"))).0);
        let (plain, full) = sheet(Some(qual_name!("rules")));
        assert!(!plain && !same(&first, &full));
        // The next documents on this thread parse neither of them again.
        let color = markup5ever::QualName::new(None, markup5ever::ns!(), "bordercolor".into());
        assert!(same(&full, &sheet(Some(color)).1));
        assert!(same(&first, &sheet(None).1));
    }
}

#[cfg(test)]
mod counter_reuse_tests {
    use super::exchanged_digits;

    #[test]
    fn only_replace_fixed_length_decimal_counters() {
        assert_eq!(exchanged_digits("Page 1 of 1", "Page 3 of 9"), Some(2));
        assert_eq!(exchanged_digits("Page 9", "Page 10"), None);
        assert_eq!(exchanged_digits("Page I", "Page V"), None);
        assert_eq!(exchanged_digits("Page i", "Page ii"), None);
    }
}
