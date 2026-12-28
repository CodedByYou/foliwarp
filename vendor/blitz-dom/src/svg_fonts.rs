//! Keep font selection and fallback in the system catalog. usvg asks fontdb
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
    files: Vec<(std::path::PathBuf, Source)>,
    bytes: usize,
}

impl Sources {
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
        let bytes = FONT_DB.with_face_data(system, |bytes, _| {
            (bytes.len() <= LIMIT - self.bytes).then(|| bytes.to_vec())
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
        let mut face = FONT_DB.face(system)?.clone();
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
    pub(crate) fn parse(&mut self, source: &[u8]) -> Result<usvg::Tree, usvg::Error> {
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
        options.font_resolver = FontResolver {
            select_font: Box::new(|font, db| {
                let system = select_font(font, &mut FONT_DB.clone())?;
                selected.lock().ok()?.local(system, db)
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
                let system = select_fallback(ch, &ids, &mut FONT_DB.clone())?;
                map.local(system, db)
            }),
        };
        usvg::Tree::from_data(source, &options)
    }
}
