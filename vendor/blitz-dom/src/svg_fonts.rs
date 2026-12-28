//! Use document fonts first, then the system fallback catalog. usvg asks fontdb
//! for bytes several times per glyph, so give the SVG its own small database
//! with a bounded snapshot of just the faces it selected.
use crate::util::FONT_DB;
use std::sync::{Arc, Mutex};
use usvg::{
    FontResolver, fontdb,
    fontdb::{Database, ID, Source},
};

#[derive(Default)]
pub(crate) struct Sources {
    fonts: Vec<Arc<Vec<u8>>>,
    catalog: Option<Arc<Database>>,
    fallback_loaded: bool,
    files: Vec<(std::path::PathBuf, Source)>,
    bytes: usize,
}

impl Sources {
    pub(crate) fn register(&mut self, fonts: &[Arc<Vec<u8>>]) {
        self.fonts = fonts.to_vec();
        self.catalog = None;
        self.fallback_loaded = false;
    }

    // Only construct fontdb metadata when an SVG actually requests text.
    // Keep IDs stable when appending fallback faces. The usvg tree retains
    // only the selected faces and their reference-counted font bytes.
    fn database(&mut self) -> &mut Arc<Database> {
        self.catalog.get_or_insert_with(|| {
            if self.fonts.is_empty() {
                return FONT_DB.clone();
            }
            let mut db = Database::new();
            for data in &self.fonts {
                db.load_font_source(Source::Binary(data.clone()));
            }
            Arc::new(db)
        })
    }

    fn with_fallback(&mut self) -> &mut Arc<Database> {
        if !self.fonts.is_empty() && !self.fallback_loaded {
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
    pub(crate) fn parse(&mut self, source: &[u8], family: Option<String>) -> Result<usvg::Tree, usvg::Error> {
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
        self.svg_fonts.register(fonts);
    }
}
