//! Use document fonts first, then the system fallback catalog. usvg asks fontdb
//! for bytes several times per glyph, so give the SVG its own small database
//! with a bounded snapshot of just the faces it selected.
use crate::util::FONT_DB;
use std::sync::{Arc, Mutex};
use usvg::{
    fontdb,
    fontdb::{Database, Source, ID},
    FontResolver,
};

#[cfg(not(all(windows, target_arch = "x86_64")))]
type FontBytes = Arc<Vec<u8>>;
#[cfg(all(windows, target_arch = "x86_64"))]
type FontBytes = Arc<dyn AsRef<[u8]> + Send + Sync>;

#[derive(Default)]
pub(crate) struct Sources {
    fonts: Vec<FontBytes>,
    embedded: Vec<(String, Arc<Vec<u8>>, f32, parley::FontStyle)>,
    pub(crate) pending: Vec<(usize, Option<String>, Option<f32>, String)>,
    catalog: Option<Arc<Database>>,
    fallback_loaded: bool,
    files: Vec<(std::path::PathBuf, Source)>,
    bytes: usize,
}

impl Sources {
    #[cfg(not(all(windows, target_arch = "x86_64")))]
    pub(crate) fn register(&mut self, fonts: &[FontBytes]) {
        self.fonts = fonts.to_vec();
        self.catalog = None;
        self.fallback_loaded = false;
    }

    #[cfg(all(windows, target_arch = "x86_64"))]
    pub(crate) fn register(&mut self, fonts: impl Iterator<Item = FontBytes>) {
        self.fonts.clear();
        self.fonts.extend(fonts);
        self.catalog = None;
        self.fallback_loaded = false;
    }

    pub(crate) fn add_embedded(
        &mut self,
        name: String,
        bytes: Arc<Vec<u8>>,
        weight: f32,
        style: parley::FontStyle,
    ) {
        self.embedded.push((name, bytes, weight, style));
        self.catalog = None;
        self.fallback_loaded = false;
    }

    // Only construct fontdb metadata when an SVG actually requests text.
    // Keep IDs stable when appending fallback faces. The usvg tree retains
    // only the selected faces and their reference-counted font bytes.
    fn database(&mut self) -> &mut Arc<Database> {
        self.catalog.get_or_insert_with(|| {
            if self.fonts.is_empty() && self.embedded.is_empty() {
                return FONT_DB.clone();
            }
            let mut db = Database::new();
            // CSS face descriptors override the names inside the SFNT.
            // Keep aliases in this document and share the original font bytes.
            for (family, bytes, weight, style) in &self.embedded {
                for id in db.load_font_source(Source::Binary(bytes.clone())) {
                    let Some(mut face) = db.face(id).cloned() else {
                        continue;
                    };
                    db.remove_face(id);
                    face.id = ID::dummy();
                    face.families = vec![(family.clone(), fontdb::Language::English_UnitedStates)];
                    face.weight = fontdb::Weight(*weight as u16);
                    face.style = match style {
                        parley::FontStyle::Normal => fontdb::Style::Normal,
                        parley::FontStyle::Italic => fontdb::Style::Italic,
                        _ => fontdb::Style::Oblique,
                    };
                    db.push_face_info(face);
                }
            }
            for data in &self.fonts {
                db.load_font_source(Source::Binary(data.clone()));
            }
            Arc::new(db)
        })
    }

    fn with_fallback(&mut self) -> &mut Arc<Database> {
        if (!self.fonts.is_empty() || !self.embedded.is_empty()) && !self.fallback_loaded {
            let db = Arc::make_mut(self.database());
            for face in FONT_DB.faces() {
                db.push_face_info(face.clone());
            }
            self.fallback_loaded = true;
        }
        self.database()
    }

    fn snapshot(&mut self, system: ID, source: &Source) -> Option<Source> {
        let Source::File(path) = source else {
            return None;
        };
        if let Some((_, data)) = self.files.iter().find(|(p, _)| p == path) {
            return Some(data.clone());
        }
        // Bound copies per HTML document, including collections used by
        // more than one chart. Larger files stay on the file-backed path.
        const LIMIT: usize = 2 * 1024 * 1024;
        if self.bytes >= LIMIT || self.files.len() >= 16 {
            return None;
        }
        let used = self.bytes;
        let bytes = self.database().with_face_data(system, |bytes, _| {
            (bytes.len() <= LIMIT - used).then(|| bytes.to_vec())
        })??;
        self.bytes += bytes.len();
        let source = Source::Binary(Arc::new(bytes));
        self.files.push((path.clone(), source.clone()));
        Some(source)
    }
}

struct Selected<'a> {
    ids: Vec<(ID, ID, fontdb::FaceInfo)>,
    sources: &'a mut Sources,
}
impl Selected<'_> {
    fn local(&mut self, system: ID, db: &mut Arc<Database>) -> Option<ID> {
        // Embedded SVGs can start from a separate clone of the empty
        // options database. Recreate any missing prefix in the same order
        // so that callback IDs always refer to the same face.
        if db.len() < self.ids.len() {
            let start = db.len();
            for (_, expected, face) in &self.ids[start..] {
                let actual = Arc::make_mut(db).push_face_info(face.clone());
                debug_assert_eq!(actual, *expected);
            }
        }
        if let Some((_, id, _)) = self.ids.iter().find(|(origin, _, _)| *origin == system) {
            return Some(*id);
        }
        let mut face = self.sources.database().face(system)?.clone();
        if let Some(data) = self.sources.snapshot(system, &face.source) {
            face.source = data;
        }
        face.id = ID::dummy();
        let local = Arc::make_mut(db).push_face_info(face.clone());
        self.ids.push((system, local, face));
        Some(local)
    }
}
impl Sources {
    pub(crate) fn parse(
        &mut self,
        source: &[u8],
        family: Option<String>,
        font_size: Option<f32>,
        css: String,
    ) -> Result<usvg::Tree, usvg::Error> {
        // Only the two callbacks for this parse share the map. No cross-render
        // state or lock is involved in shaping or drawing glyphs.
        let selected = Mutex::new(Selected {
            ids: Vec::new(),
            sources: self,
        });
        let FontResolver {
            select_font,
            select_fallback,
        } = FontResolver::default();
        let mut options = usvg::Options::default();
        if let Some(family) = family {
            options.font_family = family;
        }
        if let Some(size) = font_size.filter(|s| *s > 0.) {
            options.font_size = size;
        }
        if !css.is_empty() {
            options.style_sheet = Some(css);
        }
        options.font_resolver = FontResolver {
            select_font: Box::new(|font, db| {
                let mut map = selected.lock().ok()?;
                let system = select_font(font, map.sources.database())
                    .or_else(|| select_font(font, map.sources.with_fallback()))?;
                map.local(system, db)
            }),
            select_fallback: Box::new(|ch, exclude, db| {
                let mut map = selected.lock().ok()?;
                let ids: Vec<_> = exclude
                    .iter()
                    .map(|id| {
                        map.ids
                            .iter()
                            .find(|(_, local, _)| local == id)
                            .map(|pair| pair.0)
                    })
                    .collect::<Option<_>>()?;
                let system = select_fallback(ch, &ids, map.sources.with_fallback())?;
                map.local(system, db)
            }),
        };
        usvg::Tree::from_data(source, &options)
    }
}

impl crate::document::BaseDocument {
    /// Supply the same immutable font data as the document text shaper.
    pub fn set_inline_svg_fonts(&mut self, fonts: &[Arc<Vec<u8>>]) {
        #[cfg(not(all(windows, target_arch = "x86_64")))]
        self.svg_fonts.register(fonts);
        #[cfg(all(windows, target_arch = "x86_64"))]
        self.set_inline_svg_font_sources(fonts.iter().map(|font| font.clone() as FontBytes));
    }

    #[cfg(all(windows, target_arch = "x86_64"))]
    pub fn set_inline_svg_font_sources(&mut self, fonts: impl Iterator<Item = FontBytes>) {
        self.svg_fonts.register(fonts);
    }

    // Only percentage-sized roots depend on the final containing block.
    // Give usvg that viewport so it resolves descendants and em units there.
    pub(crate) fn resolve_svg_viewports(&mut self) {
        use crate::node::SpecialElementData;
        for (id, family, font_size, css) in std::mem::take(&mut self.svg_fonts.pending) {
            let node = &self.nodes[id];
            let layout = &node.final_layout;
            let (width, height) = (layout.content_box_width(), layout.content_box_height());
            if width <= 0. || height <= 0. {
                continue;
            }
            let mut source = String::new();
            node.write_outer_with_viewport(&mut source, Some((width, height)));
            if !source.contains("xmlns") {
                source.insert_str(4, " xmlns=\"http://www.w3.org/2000/svg\"");
            }
            if let Ok(svg) = self
                .svg_fonts
                .parse(source.as_bytes(), family, font_size, css)
            {
                self.nodes[id].element_data_mut().unwrap().special_data =
                    SpecialElementData::Image(Box::new(svg.into()));
            }
        }
    }
}

/// With one absolute dimension the viewBox supplies an aspect ratio,
/// not the missing physical dimension.
pub(crate) fn intrinsic_viewport(
    width: Option<&str>,
    height: Option<&str>,
    view_box: Option<&str>,
) -> Option<(f32, f32)> {
    if width.is_some() == height.is_some() {
        return None;
    }
    let mut values = view_box?
        .split(|c: char| c.is_ascii_whitespace() || c == ',')
        .filter(|s| !s.is_empty())
        .map(|s| s.parse::<f32>().ok().filter(|v| v.is_finite()));
    values.next()??;
    values.next()??;
    let w = values.next()??;
    let h = values.next()??;
    if values.next().is_some() || w <= 0. || h <= 0. {
        return None;
    }
    let size = width.or(height)?.trim();
    let value = size
        .strip_suffix("px")
        .unwrap_or(size)
        .parse::<f32>()
        .ok()?;
    let (x, y) = if width.is_some() {
        (value, value * h / w)
    } else {
        (value * w / h, value)
    };
    (x > 0. && y > 0. && x.is_finite() && y.is_finite()).then_some((x, y))
}
