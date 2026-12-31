// Generated decimal page numbers in simple table streams. Measure and
// paint have different wrapper trees, and must qualify independently.
use super::{Drawables, MarginBoxPosition};
use crate::gcpm::{ContentItem, CounterStyle, PageText};
use crate::paragraph::LineItem;
use crate::units::Pt;
use std::collections::HashMap;

#[derive(Default)]
pub(super) struct Counters {
    pub enabled: bool,
    /// There are later pages to reuse a box for.
    pub figures: bool,
    pages: HashMap<(MarginBoxPosition, usize), Page>,
    width: HashMap<MarginBoxPosition, (String, u32, u32, Pt, Figures)>,
    paint: HashMap<MarginBoxPosition, (String, [u32; 4], usize, [u32; 10], Figures)>,
}

type Figures = parley::TabularAlphabet;

// Only figures free of adjusted pairs may change. Any others, such as the
// total in "4 / 11", have to stay the same.
fn same_places(abc: &Figures, old: &str, new: &str) -> bool {
    match (abc.held(old), abc.held(new)) {
        (Some(0), Some(0)) => true,
        (Some(a), Some(b)) => {
            a == b && old.bytes().zip(new.bytes()).enumerate().all(|(i, (x, y))| a >> i & 1 == 0 || x == y)
        }
        _ => false,
    }
}

fn plain(html: &str) -> std::borrow::Cow<'_, str> {
    if html.contains('<') { html.replace("<span>", "").replace("</span>", "").into() } else { html.into() }
}

pub(super) fn text(items: &[ContentItem], html: &str) -> Option<String> {
    if html.len() > 128
        || !html.is_ascii()
        || html.contains('&')
        || !items
            .iter()
            .any(|item| matches!(item, ContentItem::Counter{name,..} if name=="page"))
        || !items.iter().all(|item| {
            matches!(
                item,
                ContentItem::String(_)
                    | ContentItem::Counter {
                        style: CounterStyle::Decimal,
                        ..
                    }
            )
        })
    {
        return None;
    }
    let value = html.replace("<span>", "").replace("</span>", "");
    (!value.contains(['<', '>']) && value.trim() == value && !value.contains("  ")).then_some(value)
}

// A face containing just some digits can take precedence for those
// digits only. Streams exclude @font-face and custom features. Restrict
// replay to the finite registered set, checking its fallback coverage.
pub(super) fn complete_digits(fonts: &[std::sync::Arc<fulgur_core::asset::RegisteredFont>]) -> bool {
    use skrifa::{FontRef, MetadataProvider};
    !fonts.is_empty()
        && fonts.iter().all(|bytes| {
            let Ok(face) = FontRef::new(bytes.as_slice()) else {
                return false;
            };
            let map = face.charmap();
            let present = |d: u8| map.map(d).is_some_and(|gid| gid.to_u32() != 0);
            let zero = present(b'0');
            (b'1'..=b'9').all(|d| present(d) == zero)
        })
}

fn same_pattern(old: &str, new: &str) -> bool {
    // In particular, leave numeric CSS declarations in the wrapper intact.
    let mut tag = false;
    old.len() == new.len()
        && old.bytes().zip(new.bytes()).all(|(a, b)| {
            match a {
                b'<' => tag = true,
                b'>' => tag = false,
                _ => {}
            }
            a == b || (!tag && a.is_ascii_digit() && b.is_ascii_digit())
        })
}

fn measure_face(doc: &blitz_html::HtmlDocument, value: &str) -> Option<(usize, parley::FontData, Figures)> {
    let mut todo = vec![doc.root_element().id];
    let mut found = None;
    while let Some(id) = todo.pop() {
        let node = doc.get_node(id)?;
        todo.extend(&node.children);
        let Some(t) = node
            .element_data()
            .and_then(|e| e.inline_layout_data.as_ref())
        else {
            continue;
        };
        if t.text.is_empty() {
            continue;
        }
        if found.is_some() || t.text != value || t.layout.is_rtl() || t.layout.len() != 1 {
            return None;
        }
        let mut count = 0;
        let mut face = None;
        for run in t.layout.lines().next()?.runs() {
            let font = run.font();
            if face.is_none() {
                face = Some((font.clone(), parley::TabularAlphabet::of(font)?));
            }
            let (first, abc) = face.as_ref()?;
            if font.data.id() != first.data.id() || font.index != first.index {
                return None;
            }
            let mut valid = true;
            if !run.visit_inline_glyphs(0..run.len(), |gid, _, x, range| {
                if x != 0.
                    || range != (count..count + 1)
                    || value
                        .as_bytes()
                        .get(count)
                        .and_then(|&b| abc.glyph(b as char))
                        != Some(gid)
                {
                    valid = false
                }
                count += 1;
            }) || !valid
            {
                return None;
            }
        }
        if count != value.len() {
            return None;
        }
        let (font, abc) = face?;
        found = Some((id, font, abc));
    }
    found
}

type Key = (String, u32, u32, u32, u32);

impl Counters {
    pub fn width(&self, pos: MarginBoxPosition, key: &(String, u32, u32)) -> Option<Pt> {
        let (old, h, w, value, abc) = self.width.get(&pos)?;
        (*h == key.1 && *w == key.2 && same_pattern(old, &key.0) && same_places(abc, &plain(old), &plain(&key.0)))
            .then_some(*value)
    }
    pub fn measured(
        &mut self,
        pos: MarginBoxPosition,
        key: &(String, u32, u32),
        value: &str,
        doc: &mut blitz_html::HtmlDocument,
        width: Pt,
    ) {
        let Some((node, font, abc)) = measure_face(doc, value) else { return };
        // Any registered or system font may hold some of the figures only.
        if self.enabled
            || doc.figure_face(node).is_some_and(|f| f.data.id() == font.data.id() && f.index == font.index)
        {
            self.width.insert(pos, (key.0.clone(), key.1, key.2, width, abc));
        }
    }
    pub fn reuse(
        &mut self,
        pos: MarginBoxPosition,
        key: &Key,
        value: &str,
        cache: &mut super::RenderCache,
    ) -> Option<()> {
        let (old, dims, id, gids, abc) = self.paint.get_mut(&pos)?;
        if *dims != [key.1, key.2, key.3, key.4] || !same_pattern(old, &key.0) {
            return None;
        }
        let old_key = (old.clone(), key.1, key.2, key.3, key.4);
        let (draw, _) = cache.get_mut(&old_key)?;
        let [line] = draw.paragraphs.get_mut(id)?.lines.as_mut_slice() else {
            return None;
        };
        if !line.items.iter().all(|item| {
            matches!(item,LineItem::Text(run)
            if same_pattern(&run.text,value) && same_places(abc, &run.text, value))
        }) {
            return None;
        }
        let text: std::sync::Arc<str> = value.into();
        for item in &mut line.items {
            let LineItem::Text(run) = item else {
                return None;
            };
            run.text = text.clone();
            for g in &mut run.glyphs {
                let b = value.as_bytes()[g.text_range.start];
                if b.is_ascii_digit() {
                    g.id = gids[(b - b'0') as usize]
                }
            }
        }
        let cached = cache.remove(&old_key)?;
        cache.insert(key.clone(), cached);
        old.clone_from(&key.0);
        Some(())
    }

    pub fn remember(
        &mut self,
        pos: MarginBoxPosition,
        key: &Key,
        value: &str,
        draw: &Drawables,
    ) -> Option<()> {
        if draw.paragraphs.len() != 1 {
            return None;
        }
        let (&id, p) = draw.paragraphs.iter().next()?;
        let [line] = p.lines.as_slice() else {
            return None;
        };
        let LineItem::Text(first) = line.items.first()? else {
            return None;
        };
        let abc = crate::paragraph::tabular_figures(&first.font_data, first.font_index)?;
        let held = abc.held(value)?;
        let mut at = 0;
        for item in &line.items {
            let LineItem::Text(run) = item else {
                return None;
            };
            if !std::sync::Arc::ptr_eq(&first.font_data, &run.font_data)
                || first.font_index != run.font_index
                || &*run.text != value
                || run.link.is_some()
            {
                return None;
            }
            for g in &run.glyphs {
                if g.text_range != (at..at + 1)
                    || abc.glyph(*value.as_bytes().get(at)? as char) != Some(g.id)
                    || (g.x_offset != 0. && held >> at & 1 == 0 && value.as_bytes()[at].is_ascii_digit())
                    || g.y_offset != 0.
                {
                    return None;
                }
                at += 1;
            }
        }
        if at != value.len() {
            return None;
        }
        let mut ids = [0; 10];
        for (b, id) in (b'0'..=b'9').zip(&mut ids) {
            *id = abc.glyph(b as char)?;
        }
        self.paint
            .insert(pos, (key.0.clone(), [key.1, key.2, key.3, key.4], id, ids, (*abc).clone()));
        Some(())
    }
}

/// The only markup of a margin box that depends on the page number.
pub(super) struct Live {
    /// As spelled in the box: a rule, a list of variables or plain text.
    pub source: String,
    pub texts: Vec<PageText>,
    /// The number is text of the box itself instead of generated content.
    pub plain: bool,
}

/// One number in a laid out line: paragraph, byte offset and font.
struct Mark {
    id: usize,
    at: usize,
    font: std::rc::Rc<Figures>,
}

struct Page {
    key: Key,
    number: String,
    source: std::ops::Range<usize>,
    texts: Vec<(usize, std::sync::Arc<str>)>,
    marks: Vec<Mark>,
}

// The number with one character on each side, for the kerning test.
fn around(text: &str, at: usize, len: usize) -> &str {
    let start = text[..at].chars().next_back().map_or(at, |c| at - c.len_utf8());
    let end = text[at + len..].chars().next().map_or(at + len, |c| at + len + c.len_utf8());
    &text[start..end]
}

pub(super) fn plain_page(items: &[ContentItem], page: usize, pages: usize) -> Option<PageText> {
    let mut parts = Vec::new();
    let mut at = Vec::new();
    for item in items {
        match item {
            ContentItem::String(s) => parts.push(s.clone()),
            ContentItem::Counter { name, style: CounterStyle::Decimal } if name == "page" => {
                at.push((parts.len(), CounterStyle::Decimal));
                parts.push(page.to_string());
            }
            ContentItem::Counter { name, style: CounterStyle::Decimal } if name == "pages" => parts.push(pages.to_string()),
            _ => return None,
        }
    }
    (!at.is_empty()).then(|| PageText::new(&parts, &at))
}

impl Counters {
    /// Take the box of an earlier page when only its page number differs.
    pub fn turn(
        &mut self,
        pos: MarginBoxPosition,
        rule: usize,
        key: &Key,
        page: usize,
        live: &Live,
        cache: &mut super::RenderCache,
    ) -> Option<()> {
        let known = self.pages.get_mut(&(pos, rule))?;
        let number = page.to_string();
        let (old, new) = (&known.key.0, &key.0);
        let span = known.source.clone();
        if (known.key.1, known.key.2, known.key.3, known.key.4) != (key.1, key.2, key.3, key.4)
            || known.number.len() != number.len()
            || old.len() != new.len()
            || new.get(span.clone()) != Some(live.source.as_str())
            || old.as_bytes()[..span.start] != new.as_bytes()[..span.start]
            || old.as_bytes()[span.end..] != new.as_bytes()[span.end..]
            || cache.contains_key(key)
        {
            return None;
        }
        let len = number.len();
        let mut texts = Vec::with_capacity(known.texts.len());
        for (id, old) in &known.texts {
            let mut new = old.to_string();
            for mark in known.marks.iter().filter(|m| m.id == *id) {
                new.replace_range(mark.at..mark.at + len, &number);
            }
            texts.push((*id, std::sync::Arc::<str>::from(new)));
        }
        for mark in &known.marks {
            let find = |texts: &[(usize, std::sync::Arc<str>)]| {
                texts.iter().find(|t| t.0 == mark.id).map(|t| around(&t.1, mark.at, len).to_owned())
            };
            if !same_places(&mark.font, &find(&known.texts)?, &find(&texts)?) {
                return None;
            }
        }
        let mut drawn = cache.remove(&known.key)?;
        for (id, text) in &texts {
            let Some(paragraph) = drawn.0.paragraphs.get_mut(id) else { continue };
            for item in paragraph.lines.iter_mut().flat_map(|line| &mut line.items) {
                let LineItem::Text(run) = item else { continue };
                run.text = text.clone();
                for g in &mut run.glyphs {
                    let mark = known.marks.iter()
                        .find(|m| m.id == *id && (m.at..m.at + len).contains(&g.text_range.start));
                    if let Some(gid) = mark.and_then(|m| m.font.glyph(text.as_bytes()[g.text_range.start] as char)) {
                        g.id = gid;
                    }
                }
            }
        }
        cache.insert(key.clone(), drawn);
        known.key = key.clone();
        known.number = number;
        known.texts = texts;
        Some(())
    }

    /// Prove where a freshly laid out box shows its page number.
    pub fn learn(
        &mut self,
        pos: MarginBoxPosition,
        rule: usize,
        key: &Key,
        page: usize,
        live: &Live,
        css: &str,
        doc: &mut blitz_dom::BaseDocument,
        draw: &Drawables,
    ) {
        let mut faces = Vec::new();
        let found = self.find(key, page, live, css, doc, draw, &mut faces)
            .filter(|_| faces.iter().all(|(brush, font): &(usize, parley::FontData)| {
                doc.figure_face(*brush).is_some_and(|f| f.data.id() == font.data.id() && f.index == font.index)
            }));
        match found {
            Some(entry) => self.pages.insert((pos, rule), entry),
            None => self.pages.remove(&(pos, rule)),
        };
    }

    fn find(
        &self,
        key: &Key,
        page: usize,
        live: &Live,
        css: &str,
        doc: &blitz_dom::BaseDocument,
        draw: &Drawables,
        faces: &mut Vec<(usize, parley::FontData)>,
    ) -> Option<Page> {
        let start = key.0.rfind(&live.source)?;
        let number = page.to_string();
        // Generated content by its own node. A brush carries the same id.
        let mut nodes: Vec<(usize, &PageText)> = Vec::new();
        if !live.plain {
            for (_, node) in doc.tree() {
                for id in [node.before, node.after].into_iter().flatten() {
                    match generated(doc, id, &live.texts, &number) {
                        Ok(Some(text)) => {
                            // A fixed string could be spelled like this one.
                            if let [only] = text.parts.as_slice()
                                && (css.contains(&format!("\"{only}\"")) || css.contains(&format!("'{only}'")))
                            {
                                return None;
                            }
                            nodes.push((id, text));
                        }
                        Ok(None) => {}
                        Err(()) => return None,
                    }
                }
            }
        }
        let mut entry = Page {
            key: key.clone(),
            number,
            source: start..start + live.source.len(),
            texts: Vec::new(),
            marks: Vec::new(),
        };
        let mut left = nodes.len();
        for (id, node) in doc.tree() {
            let Some(t) = node.element_data().and_then(|e| e.inline_layout_data.as_ref()) else { continue };
            if t.text.is_empty() {
                continue;
            }
            let mut places: Vec<(usize, &PageText)> = Vec::new();
            if live.plain {
                let [text] = live.texts.as_slice() else { return None };
                if !entry.texts.is_empty() || t.text != text.parts.concat() || t.layout.is_rtl() {
                    return None;
                }
                places.push((0, text));
            } else if !nodes.is_empty() {
                let mut last = None;
                for run in t.layout.lines().flat_map(|line| line.runs()) {
                    for cluster in run.clusters() {
                        let brush = cluster.first_style().brush.id;
                        if last == Some(brush) {
                            continue;
                        }
                        last = Some(brush);
                        let Some(&(_, text)) = nodes.iter().find(|n| n.0 == brush) else { continue };
                        let at = cluster.text_range().start;
                        if run.is_rtl() || !t.text[at..].starts_with(&text.parts.concat()) {
                            return None;
                        }
                        places.push((at, text));
                    }
                }
            }
            if places.is_empty() {
                continue;
            }
            left = left.checked_sub(if live.plain { 0 } else { places.len() })?;
            let from = entry.marks.len();
            self.mark(id, node, &t.text, &places, draw, &mut entry)?;
            let mut open = entry.marks[from..].len();
            for run in t.layout.lines().flat_map(|line| line.runs()) {
                for cluster in run.clusters() {
                    if entry.marks[from..].iter().any(|m| m.at == cluster.text_range().start) {
                        open = open.checked_sub(1)?;
                        let brush = cluster.first_style().brush.id;
                        if run.is_rtl() || faces.iter().any(|f| f.0 == brush && f.1.data.id() != run.font().data.id()) {
                            return None;
                        }
                        if faces.iter().all(|f| f.0 != brush) {
                            faces.push((brush, run.font().clone()));
                        }
                    }
                }
            }
            if open != 0 {
                return None;
            }
        }
        (left == 0 && !(live.plain && entry.texts.is_empty())).then_some(entry)
    }

    // Every figure must be drawn once, by its nominal glyph, in a face that
    // has all ten at one width and whose lookups cannot tell them apart.
    fn mark(
        &self,
        id: usize,
        node: &blitz_dom::Node,
        text: &str,
        places: &[(usize, &PageText)],
        draw: &Drawables,
        entry: &mut Page,
    ) -> Option<()> {
        use taffy::Overflow::{Clip, Hidden};
        // Clipped runs drop glyphs by their ink.
        if matches!(node.style.overflow.x, Hidden | Clip) || matches!(node.style.overflow.y, Hidden | Clip) {
            return None;
        }
        let len = entry.number.len();
        let mut wanted: Vec<usize> = Vec::new();
        for (start, shown) in places {
            wanted.extend(shown.at.as_ref()?.iter().map(|at| start + at));
        }
        let mut runs = Vec::new();
        for item in draw.paragraphs.get(&id)?.lines.iter().flat_map(|line| &line.items) {
            if let LineItem::Text(run) = item {
                if &*run.text != text {
                    return None;
                }
                runs.push(run);
            }
        }
        for at in wanted {
            if text.get(at..at + len)? != entry.number {
                return None;
            }
            let mut font = None;
            for i in at..at + len {
                let mut hits = runs.iter()
                    .flat_map(|run| run.glyphs.iter().map(move |g| (*run, g)))
                    .filter(|(_, g)| g.text_range.start <= i && i < g.text_range.end);
                let (run, glyph) = hits.next()?;
                if hits.next().is_some() || glyph.text_range != (i..i + 1) || !run.decoration.line.is_none() {
                    return None;
                }
                let abc = crate::paragraph::tabular_figures(&run.font_data, run.font_index)?;
                if abc.glyph(text.as_bytes()[i] as char) != Some(glyph.id)
                    || font.get_or_insert_with(|| run.font_data.clone()).as_ptr() != run.font_data.as_ptr()
                    || !text.chars().all(|c| abc.inert(c))
                    || abc.held(around(text, at, len)).is_none()
                {
                    return None;
                }
                if i == at {
                    entry.marks.push(Mark { id, at, font: abc });
                }
            }
        }
        entry.texts.push((id, text.into()));
        Some(())
    }
}

// The page text that a pseudo-element shows, if any. Refuse a different text
// with the same number in it, since its origin is unknown.
fn generated<'a>(
    doc: &blitz_dom::BaseDocument,
    id: usize,
    texts: &'a [PageText],
    number: &str,
) -> Result<Option<&'a PageText>, ()> {
    use style::values::generics::counters::{Content, ContentItem as Item};
    let Some(css) = doc.get_node(id).and_then(|n| n.primary_styles()) else { return Err(()) };
    let Content::Items(data) = &css.get_counters().content else { return Ok(None) };
    let items = &data.items[..data.alt_start];
    let text = texts.iter().find(|text| {
        text.parts.len() == items.len()
            && text.parts.iter().zip(items).all(|(a, b)| matches!(b, Item::String(b) if **b == **a))
    });
    if text.is_none() && items.iter().any(|item| matches!(item, Item::String(s) if s.contains(number))) {
        return Err(());
    }
    Ok(text)
}
