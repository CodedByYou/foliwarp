//! Bounded replay of a rectangular text table. The full renderer
//! is the transaction fallback until the last row has been validated.
use crate::convert::ConvertContext;
use crate::drawables::Drawables;
use crate::gcpm::running::RunningElementStore;
use crate::pagination_layout::{
    self as pages, Fragment, PaginationGeometry, PaginationGeometryTable,
};
use crate::paragraph::{LineItem, ShapedGlyphRun};
use crate::units::F32Units;
use blitz_dom::node::SpecialElementData;
use blitz_html::HtmlDocument;
use std::collections::HashMap;

const FIRST: usize = 16;
const TAIL: usize = 48;

#[derive(Default)]
pub(crate) struct Rows<'a> {
    pub workspace: Option<(HtmlDocument, f32)>,
    input: &'a str,
    file: Option<file::Window<'a>>,
    cols: usize,
    pub needs_more_rows: bool,
    // A row whose text did not fit the preview's automatic columns.
    pub overflow: Option<usize>,
    patterns: Vec<u8>,
    representatives: Vec<usize>,
    window: usize,
    pub first_cell: usize,
    // A stripe is a row background, clipped by cells in document space.
    // Its borders and fills must share the original row snapping phase.
    pub row_paint: bool,
    footer: bool,
    following: bool,
    count: usize,
    pages: Vec<Cut>,
    slots: Vec<Slot>,
    origin: (f32, f32),
    first: f32,
    band: f32,
    height: f32,
    painted: usize,
    // One paint template per resolved slot, shared across page batches.
    paint_templates: Option<Box<Drawables>>,
    cell_geometry: PaginationGeometryTable,
    fonts: std::collections::HashMap<(usize, u32), (parley::FontData, std::sync::Arc<crate::paragraph::FontProgram>)>,
}

struct Slot {
    id: usize,
    x: f32,
    width: f32,
    height: f32,
    baseline: f32,
    middle: f32,
    limits: Option<(f32, f32)>,
    empty: Option<Box<crate::drawables::BlockEntry>>,
    backgrounds: Option<Box<Vec<crate::draw_primitives::TableBackground>>>,
    prepared: Option<parley::PlainStyle<blitz_dom::node::TextBrush>>,
    seen: [u16; 512],
    first: Option<Box<(Box<[u8]>, Ink)>>,
    cache: HashMap<Vec<u8>, Ink>,
    figures: Figures,
    solid: Option<SolidCell>,
}

// Cache only the static paint of an opaque, one-line slot. In particular,
// never cache a page-end rule, a snapped block size or an absolute origin.
struct SolidCell {
    inset: f32,
    top: (f32, f32),
    width: f32,
    fill: Option<[u8; 4]>,
    rule: Option<[u8; 4]>,
}

impl SolidCell {
    fn new(block: &crate::drawables::BlockEntry, raw: &taffy::Layout) -> Option<Self> {
        let style = &block.style;
        let edges = style.collapsed_borders?;
        if !block.visible
            || style.has_radius()
            || style.empty_image_frame
            || style.table_backgrounds.is_some()
            || !style.box_shadows.is_empty()
            || style.rule_segments.is_some()
            || style.join_trim != [false; 3]
            || style.repeat_close_after.is_some()
            || edges[1..].iter().any(|e| e.1 && e.0.to_f32() > 0.)
            || style.background_color.is_some_and(|bg| bg[3] != 255)
        {
            return None;
        }
        let rule = if edges[0].1 && edges[0].0.to_f32() > 0. {
            if edges[0].0.to_f32() != 0.75
                || style.border_styles[0] != crate::draw_primitives::BorderStyleValue::Solid
                || style.border_colors[0][3] != 255
            {
                return None;
            }
            Some(style.border_colors[0])
        } else {
            None
        };
        Some(Self {
            width: block.layout_size?.width.to_f32(),
            inset: style.content_inset().0,
            top: (raw.padding.top, raw.border.top),
            fill: style.background_color,
            rule,
        })
    }

    fn paint(
        &self,
        canvas: &mut crate::draw_primitives::Canvas<'_, '_>,
        x: f32,
        y: f32,
        height: f32,
        shift: f32,
    ) {
        let mut draw = |[r, g, b, _]: [u8; 4], top, h| {
            if let Some(rect) = krilla::geom::Rect::from_xywh(x, top, self.width, h) {
                canvas
                    .surface
                    .fill_opaque_rect(rect, krilla::color::rgb::Color::new(r, g, b));
            }
        };
        if let Some(color) = self.fill {
            draw(color, y, height);
        }
        if let Some(color) = self.rule {
            draw(color, y + shift.floor() * 0.75, 0.75);
        }
    }
}

struct Cut {
    start: usize,
    raw: f32,
    snap: f32,
    top: f32,
}

fn take<'a>(input: &mut &'a str, prefix: &str) -> Option<()> {
    *input = input
        .trim_start_matches([' ', '\n', '\t', '\r'])
        .strip_prefix(prefix)?;
    Some(())
}

// End tags of rows and cells may be left out.
fn optional(input: &mut &str, prefix: &str) {
    let rest = input.trim_start_matches([' ', '\n', '\t', '\r']);
    *input = rest.strip_prefix(prefix).unwrap_or(rest);
}

fn tag<'a>(input: &mut &'a str, name: &str) -> Option<&'a str> {
    take(input, name)?;
    let (attr, rest) = input.split_once('>')?;
    if !attr.is_empty() {
        if !attr.starts_with(char::is_whitespace) {
            return None;
        }
        let quoted = attr.trim_start().strip_prefix("class=")?;
        let class = quoted
            .strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
            .or_else(|| quoted.strip_prefix('\'')?.strip_suffix('\''))?;
        if !class
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b' '))
        {
            return None;
        }
    }
    *input = rest;
    Some(attr)
}

// The last validated opening tag in each column often recurs for
// thousands of rows. A hit includes the closing '>', so a different
// class, attribute or whitespace takes the full parser again.
#[derive(Clone, Copy, Default)]
struct CellTag<'a> {
    opening: &'a str,
    attrs: &'a str,
    trimmed: bool,
}

#[inline]
fn cell<'a>(input: &mut &'a str, previous: &mut CellTag<'a>) -> Option<(&'a str, &'a str)> {
    if !previous.opening.is_empty()
        && let Some(rest) = input.strip_prefix(previous.opening)
    {
        *input = rest;
    } else {
        let start = *input;
        let attrs = tag(input, "<td")?;
        *previous = CellTag {
            opening: &start[..start.len() - input.len()],
            attrs,
            trimmed: previous.trimmed,
        };
    }

    // Locate the end of the value and check for HTML whitespace
    // normalization in one pass. Preserve Unicode trimming at the edges.
    let mut space = true;
    let mut end = None;
    for (i, &byte) in input.as_bytes().iter().take(257).enumerate() {
        if byte == b'<' {
            let (mut text, mut rest) = input.split_at(i);
            if let Some(tail) = rest.strip_prefix("</td>") {
                if end.is_some() || i != 0 && space {
                    return None;
                }
                rest = tail;
            } else if ["<td", "<tr", "</tr>", "</tbody>", "</table>"].iter().any(|t| rest.starts_with(t)) {
                // The end tag is optional. Collapsible whitespace in front
                // of it never paints, unless the document preserves it.
                if let Some(end) = end {
                    text = &text[..end];
                    previous.trimmed = true;
                } else if i != 0 && space {
                    text = &text[..i - 1];
                    previous.trimmed = true;
                }
            } else {
                return None;
            }
            if let (Some(a), Some(b)) = (text.as_bytes().first(), text.as_bytes().last())
                && (!a.is_ascii() || !b.is_ascii())
                && text.trim().len() != text.len()
            {
                return None;
            }
            *input = rest;
            return Some((previous.attrs, text));
        }
        let gap = matches!(byte, b' ' | b'\n' | b'\t' | b'\r');
        if end.is_some() {
            if !gap {
                return None;
            }
        } else if gap && (space || byte != b' ') {
            // Only a line break or a second space ends the value.
            if i == 0 {
                return None;
            }
            end = Some(i - usize::from(space));
        } else if byte < 32 {
            return None;
        }
        space = byte == b' ';
    }
    None
}

// Decode exactly once, using the tokenizer's entity table. Ambiguous or
// malformed references and whitespace normalization require the full parser.
fn decoded(value: &str) -> Option<std::borrow::Cow<'_, str>> {
    let Some((head, mut rest)) = value.split_once('&') else {
        return Some(value.into());
    };
    let mut out = String::from(head);
    loop {
        let (name, tail) = rest.split_at(rest.find(';')? + 1);
        if let Some(num) = name.strip_prefix('#') {
            let digits = num.strip_suffix(';')?;
            let n = if let Some(hex) = digits.strip_prefix(['x', 'X']) {
                u32::from_str_radix(hex, 16).ok()?
            } else {
                digits.parse().ok()?
            };
            if n < 32 || (127..=159).contains(&n) || digits.contains('+') {
                return None;
            }
            out.push(char::from_u32(n)?);
        } else {
            let &(a, b) = blitz_dom::NAMED_ENTITIES.get(name)?;
            if a < 32 {
                return None;
            }
            out.push(char::from_u32(a)?);
            if b != 0 {
                out.push(char::from_u32(b)?)
            }
        }
        let Some((part, more)) = tail.split_once('&') else {
            out.push_str(tail);
            break;
        };
        out.push_str(part);
        rest = more;
    }
    if out.starts_with(' ') || out.ends_with(' ') || out.contains("  ") {
        return None;
    }
    Some(out.into())
}

fn ordinary_table(mut attrs: &str) -> Option<()> {
    while !attrs.trim().is_empty() {
        if !attrs.starts_with(char::is_whitespace) {
            return None;
        }
        let (key, tail) = attrs.trim_start().split_once('=')?;
        if !matches!(key, "id" | "class" | "role" | "width" | "summary" | "style")
            && !key.starts_with("data-")
            && !key.starts_with("aria-")
        {
            return None;
        }
        let quote = tail.chars().next()?;
        if !matches!(quote, '\'' | '"') {
            return None;
        }
        let (value, next) = tail[1..].split_once(quote)?;
        if key == "style" && value.trim().trim_end_matches(';').trim() != "table-layout:fixed" {
            return None;
        }
        if value.contains(['<', '>']) {
            return None;
        }
        attrs = next;
    }
    Some(())
}

// The preview is only a proof for a narrow CSS subset. Reject unknown
// declarations, dynamic selectors and page variants before constructing it.
fn simple_rules(css: &str, row_paint: &mut bool) -> bool {
    let mut clean = String::new();
    let mut css = css;
    if css.contains("/*") {
        while let Some((chunk, rest)) = css.split_once("/*") {
            let Some((_, tail)) = rest.split_once("*/") else {
                return false;
            };
            clean.push_str(chunk);
            clean.push(' ');
            css = tail;
        }
        clean.push_str(css);
        css = &clean;
    }
    let mut open = 0usize;
    let mut input = css;
    while let Some(i) = input.find(['{', '}']) {
        let piece = &input[..i];
        let left = input.as_bytes()[i] == b'{';
        input = &input[i + 1..];
        let (props, selector) = if left {
            piece.rsplit_once(';').unwrap_or(("", piece))
        } else {
            (piece, "")
        };
        for prop in props.split(';').map(str::trim).filter(|s| !s.is_empty()) {
            let Some((name, value)) = prop.split_once(':') else {
                return false;
            };
            match name.trim() {
                "background" if !value.contains(['(', ')', ',']) => {}
                "font" | "font-family" | "font-size" | "font-weight" | "font-style"
                | "line-height" | "color" | "text-align" | "letter-spacing" | "white-space"
                | "background-color" | "box-sizing" | "padding" | "margin" | "margin-bottom"
                | "width" | "table-layout" | "border-collapse" | "border-bottom" | "size"
                | "justify-content" | "align-items" | "flex-direction" | "gap" => {}
                "content" if open >= 2 => {}
                "display" if value.trim() == "flex" => {}
                "text-transform" | "border-left" | "border-radius" => {}
                _ => return false,
            }
        }
        if !left {
            if open == 0 {
                return false;
            }
            open -= 1;
            continue;
        }
        open += 1;
        let sel = selector.trim();
        if matches!(
            sel,
            "@page" | "@top-left" | "@top-center" | "@top-right"
                | "@bottom-left" | "@bottom-center" | "@bottom-right"
        ) || (sel.starts_with("@media (") && sel.ends_with(')') && !sel[1..].contains('@'))
        {
            continue;
        }
        if sel.strip_prefix("@layer ").is_some_and(|name| {
            name.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
        }) {
            continue;
        }
        // Unwrap a simple specificity reset solely for selector validation.
        let sel = sel
            .strip_prefix(":where(")
            .and_then(|s| s.strip_suffix(')'))
            .unwrap_or(sel);
        // Preview slots include row parity and both neighbours. Only a
        // single solid fill may vary here, never geometry or generated ink.
        if matches!(sel, "tr:nth-child(even)" | "tr:nth-child(odd)") {
            let Some((prop, color)) = input.split('}').next().and_then(|s| s.split_once(':')) else {
                return false;
            };
            let Some(hex) = color.trim().trim_end_matches(';').trim().strip_prefix('#') else {
                return false;
            };
            if !matches!(prop.trim(), "background" | "background-color")
                || !matches!(hex.len(), 3 | 6) || !hex.bytes().all(|b| b.is_ascii_hexdigit())
            {
                return false;
            }
            *row_paint = true;
            continue;
        }
        let mut plain = sel
            .replace("tr:nth-child(even)", "tr")
            .replace("tr:nth-child(odd)", "tr")
            .replace(":is(th, td)", "td")
            .replace(":is(td, th)", "td");
        // Every column owns its preview slot, so a cell's position in its
        // row is as static as its class. Row positions stay excluded.
        for edge in [":first-child", ":last-child"] {
            for cell in ["td", "th"] {
                let from = format!("{cell}{edge}");
                while let Some(i) = plain.find(&from) {
                    let before = plain[..i].bytes().next_back();
                    let after = plain[i + from.len()..].bytes().next();
                    if before.is_some_and(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'#'))
                        || after.is_some_and(|b| !(b.is_ascii_whitespace() || matches!(b, b',' | b'>')))
                    {
                        return false;
                    }
                    plain.replace_range(i..i + from.len(), cell);
                }
            }
        }
        if !plain.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || b.is_ascii_whitespace()
                || matches!(b, b'.' | b'-' | b'_' | b',' | b'>' | b'*' | b'#')
        }) {
            return false;
        }
        if plain.split(',').any(|s| {
            matches!(
                s.rsplit('>')
                    .next()
                    .and_then(|t| t.split_whitespace().last()),
                Some("tr" | "thead" | "tbody")
            )
        }) {
            return false;
        }
    }
    open == 0 && input.trim().is_empty()
}

mod file;

/// A validated row index. Each retry reuses its row boundaries and style IDs.
pub struct Scan<'a> {
    row_paint: bool,
    prefix: std::borrow::Cow<'a, str>,
    // The rows, and the same text up to the end of the document. The last
    // cell may end at the table's own end tag.
    body: &'a str,
    source: &'a str,
    suffix: std::borrow::Cow<'a, str>,
    foot: bool,
    following: bool,
    cols: usize,
    kinds: Vec<u8>,
    ends: Vec<u32>,
    probes: [(usize, usize); 32],
}

// Typical advances of a proportional face, to rank candidates for the
// preview. They never decide whether a value fits.
const TYPICAL: [u8; 256] = {
    let mut widths = [0; 256];
    let mut i = 0;
    while i < 256 {
        widths[i] = typical(i as u8);
        i += 1;
    }
    widths
};
const fn typical(byte: u8) -> u8 {
    match byte {
        b'i' | b'j' | b'l' | b'I' | b'.' | b',' | b':' | b';' | b'\'' | b'|' | b'!' | b' ' => 5,
        b'f' | b't' | b'r' | b'-' | b'(' | b')' | b'/' => 6,
        b'm' | b'M' | b'W' | b'%' | b'@' => 17,
        b'w' | b'A'..=b'Z' | b'&' => 14,
        _ => 10,
    }
}

const BLANK: [char; 4] = [' ', '\n', '\t', '\r'];
type Style<'s> = (&'s str, Vec<(&'s str, bool)>);

struct Batch<'s> {
    styles: Vec<Style<'s>>,
    kinds: Vec<u8>,
    ends: Vec<u32>,
    trimmed: bool,
}

impl<'a> Scan<'a> {
    pub fn new(html: &'a str) -> Option<Self> {
        // The prefix is short, so a page without a table is turned away
        // after a bounded search.
        let limit = html.floor_char_boundary(65536 + 256);
        let head = html[..limit].find("</thead>")? + 8;
        let gap = html[head..].len() - html[head..].trim_start().len();
        let (prefix, source) = html.split_at(head + gap);
        let source = source.strip_prefix("<tbody>").unwrap_or(source);
        if prefix.len() > 65536 {
            return None;
        }
        // Every streamed row has a start tag. Do not study the styles of a
        // document that cannot reach the row minimum below.
        if source.split('<').filter(|tag| tag.starts_with("tr")).take(192).count() < 192 {
            return None;
        }
        let row_paint = Self::check_prefix(prefix, source)?;
        let mut probes = [(0, 0); 32];
        let batch = Self::batch(source, &mut probes, 0)?;
        if batch.kinds.len() < 192 || batch.trimmed && prefix.contains("white-space") {
            return None;
        }
        let body = &source[..*batch.ends.last()? as usize];
        let input = source[body.len()..].trim_start_matches(BLANK);
        let suffix = input.strip_prefix("</tbody>").unwrap_or(input);
        let (foot, following) = Self::check_suffix(suffix)?;
        Some(Self {
            row_paint, prefix: prefix.into(), body, source, suffix: suffix.into(),
            foot, following, cols: batch.styles.first()?.1.len(),
            kinds: batch.kinds, ends: batch.ends, probes,
        })
    }

    fn check_prefix(prefix: &str, source: &str) -> Option<bool> {
        // Ignore only flat selectors proven absent from the validated markup.
        let relevant = without_unused_rules(prefix, source);
        let lower = relevant.to_ascii_lowercase();
        if !prefix.contains("<thead>")
            || lower.matches("<table").count() != 1
            || lower.matches("<body").count() > 1
            || lower.matches("<tbody").count() != 0
            || lower.contains("contenteditable")
            || lower.contains("hidden")
            || lower.contains("dir ")
            || !prefix.trim_end().ends_with("</thead>")
            || (lower.contains("<body") && !prefix.contains("<body>"))
            || [
                "<link",
                "<script",
                "<base",
                "<iframe",
                "<svg",
                "<template",
                "<a ",
                "<!--",
                "@import",
                "@supports",
                "@container",
                "@font",
                "\\",
                "::",
                "dir=",
                "counter-increment",
                "counter-reset",
                "target-",
                "string-set",
                "position:",
                " transform:",
                "writing-mode",
                "vertical-align",
                "break-",
                "overflow",
                "rowspan",
                "colspan",
                "float:",
                "grid-",
                "column-count",
                "calc(",
                "var(",
                "!important",
            ]
            .iter()
            .any(|bad| lower.contains(bad))
        {
            return None;
        }
        // Without its own tag the body starts after the last head element.
        let (_, markup) = match prefix.split_once("<body>") {
            Some(parts) => parts,
            None => prefix.split_at(prefix.rfind("</style>")? + 8),
        };
        let (intro, rest) = markup.split_once("<table")?;
        let (attrs, table) = rest.split_once('>')?;
        ordinary_table(attrs)?;
        // The only preceding content allowed is normal-flow content. Neither
        // descendants of the table nor its siblings may depend on its height.
        let mut depth = 0usize;
        for part in intro.split('<').skip(1) {
            let tag = part.split_once('>')?.0;
            if tag.starts_with("img ") && !tag.contains("style") {
                continue;
            }
            if matches!(tag, "/div" | "/h1" | "/p" | "/span") {
                depth = depth.checked_sub(1)?;
            } else if matches!(tag.split(' ').next()?, "div" | "h1" | "p" | "span")
                && !tag.contains("style")
            {
                depth += 1;
            } else {
                return None;
            }
        }
        if depth != 0
            || !table.trim_start().starts_with("<thead>")
            || table.matches("<tr>").count() != 1
            || lower.matches("<style").count() != lower.matches("<style>").count()
            || lower.contains("url(")
            || lower.contains("style =")
            || table.split('<').skip(1).any(|piece| {
                let Some((tag, _)) = piece.split_once('>') else {
                    return true;
                };
                !matches!(tag, "thead" | "/thead" | "tr" | "/tr" | "th" | "/th")
                    && !tag.starts_with("th ")
            })
            || lower.matches("style=").count() != table.matches(" style=\"width:").count() + attrs.matches(" style=").count()
            || table.contains("<!--")
            || table.contains("&#")
            || table.contains("<td")
            || table.split(" style=\"width:").skip(1).any(|part| {
                let Some((width, _)) = part.split_once('"') else {
                    return true;
                };
                !width
                    .trim()
                    .trim_end_matches(';')
                    .trim_end()
                    .strip_suffix('%')
                    .is_some_and(|n| n.trim().parse::<f32>().is_ok_and(|v| v > 0. && v <= 100.))
            })
        {
            return None;
        }
        let mut row_paint = false;
        for part in lower.split("<style>").skip(1) {
            if !simple_rules(part.split_once("</style>")?.0, &mut row_paint) {
                return None;
            }
        }
        Some(row_paint)
    }

    fn batch<'s>(source: &'s str, probes: &mut [(usize, usize); 32], base: usize) -> Option<Batch<'s>> {
        let mut input = source;
        // Intern row styles by exact attributes and occupancy, then include
        // both neighbours for collapsed edge ownership. One byte per body row.
        let mut styles = Vec::<(&str, Vec<(&str, bool)>)>::new();
        let mut shape = Vec::new();
        let mut kinds = Vec::new();
        let mut ends = vec![0u32];
        let mut tags = [CellTag::default(); 32];
        while !input.is_empty() && !["</tbody>", "</table>"].iter().any(|t| input.trim_start_matches(BLANK).starts_with(t)) {
            let tr = tag(&mut input, "<tr")?;
            shape.clear();
            while input.starts_with("<td") || input.trim_start_matches(BLANK).starts_with("<td") {
                let (attr, value) = cell(&mut input, tags.get_mut(shape.len())?)?;
                // Width only prioritizes probes. It never decides fit.
                let probe = &mut probes[shape.len()];
                if value.len() * 17 > probe.1 {
                    let width = value.bytes().map(|b| TYPICAL[b as usize] as usize).sum();
                    if width > probe.1 {
                        *probe = (base + kinds.len(), width);
                    }
                }
                shape.push((attr, value.is_empty()));
            }
            optional(&mut input, "</tr>");
            if shape.is_empty() || styles.first().is_some_and(|s| s.1.len() != shape.len()) {
                return None;
            }
            let idx = styles
                .iter()
                .position(|s| s.0 == tr && s.1 == shape)
                .unwrap_or_else(|| {
                    styles.push((tr, shape.clone()));
                    styles.len() - 1
                });
            if idx >= 32 {
                return None;
            }
            kinds.push(idx as u8);
            ends.push(u32::try_from(source.len() - input.len()).ok()?);
        }
        Some(Batch { styles, kinds, ends, trimmed: tags.iter().any(|t| t.trimmed) })
    }

    fn check_suffix(suffix: &str) -> Option<(bool, bool)> {
        let (foot, after) = suffix.split_once("</table>")?;
        let foot = foot.trim();
        let after = after.trim();
        let after = after.strip_suffix("</html>").unwrap_or(after).trim_end();
        let following = after.strip_suffix("</body>").unwrap_or(after).trim();
        if !foot.is_empty() {
            let mut row = foot.strip_prefix("<tfoot>")?.trim();
            tag(&mut row, "<tr")?;
            while row.trim_start().starts_with("<td") {
                cell(&mut row, &mut CellTag::default())?;
            }
            take(&mut row, "</tr>")?;
            take(&mut row, "</tfoot>")?;
            if !row.trim().is_empty() {
                return None;
            }
        }
        // Only move an atomic, single paragraph that stays on the last page.
        if !following.is_empty() {
            let p = following
                .strip_prefix("<p>")
                .and_then(|x| x.strip_suffix("</p>"))
                .or_else(|| following.strip_prefix("<div>")?.strip_suffix("</div>"))?;
            if p.contains('<') || p.trim().is_empty() {
                return None;
            }
        }
        Some((!foot.is_empty(), !following.is_empty()))
    }

    pub fn preview<'b>(&'b self, extended: bool, paged_js: bool, extra: &[usize], file: Option<&'b std::fs::File>) -> Option<(Rows<'b>, String)> {
        let Self { ref prefix, body, ref suffix, cols, ref kinds, ref probes, .. } = *self;
        let mut file = file.map(|f| file::Window::new(f, &self.ends, prefix.len() + "<tbody>".len()));
        let mut sample = String::new();
        let mut append = |first: usize, end: usize| -> Option<()> {
            let part = match file.as_mut() {
                Some(f) => f.rows(first, end)?,
                None => &body[self.ends[first] as usize..self.ends[end] as usize],
            };
            sample.push_str(part);
            Some(())
        };
        let (foot, following) = (self.foot, self.following);
        let count = kinds.len();
        let mut patterns = Vec::with_capacity(count);
        let mut keys = Vec::new();
        let mut representatives = Vec::new();
        // Spend the preview budget on both ends. A wide final cell can
        // change every automatic track even if it is shorter than the IDs
        // above it. Lay it out with the actual solver before painting.
        // For a terminal body, the unit of replay is the previous,
        // current and next row plus stripe parity. Probe both ends with
        // two full periods. Distinct interior patterns and candidate
        // maxima are still included below, regardless of their position.
        // A footer or following content needs the original stitched phase.
        let compact = !extended && !paged_js && !foot && !following;
        let first = if compact { 4 } else if extended { 48 } else { FIRST };
        let tail = if compact {
            // Each row contributes itself and its cells. Count the header,
            // round up to a complete stripe, and keep at least two periods.
            let minimum = blitz_dom::MIN_COMPACT_TABLE_ITEMS.div_ceil(cols + 1);
            minimum.saturating_sub(first + 1).max(4).next_multiple_of(2)
        } else if !extended && !foot && !following {
            32
        } else {
            TAIL
        };
        append(0, first)?;
        let mut window = first;
        // Include candidate maxima in their real stripe and edge context.
        // A byte count selects measurements only. Fit always uses Parley.
        let mut included = 0;
        let mut wanted: Vec<usize> = probes[..cols].iter().map(|p| p.0).chain(extra.iter().copied()).collect();
        wanted.sort_unstable();
        for row in wanted {
            if row < first || row >= count - tail || row < included {
                continue;
            }
            let start = row - (2 - row % 2);
            append(start, start + 4)?;
            included = start + 3;
            window += 4;
        }
        for r in 0..count {
            let key = (
                r % 2,
                kinds.get(r.wrapping_sub(1)).copied(),
                kinds[r],
                kinds.get(r + 1).copied(),
            );
            let idx = if let Some(i) = keys.iter().position(|k| *k == key) {
                i
            } else {
                if keys.len() >= 32 || (keys.len() + 1) * cols > 256 {
                    return None;
                }
                let pos = if r < first - 1 {
                    r
                } else if r + 1 == count {
                    // Match final selector parity as well as the preceding row.
                    // Retain the stitched 1/64px phase for footer and sibling
                    // snapping by removing a whole number of 64-row groups.
                    if window + tail >= count {
                        return None;
                    }
                    let n = if !foot && !following {
                        tail + count % 2
                    } else {
                        TAIL + (count - window - TAIL) % 64
                    };
                    append(count - n, count)?;
                    window += n;
                    window - 1
                } else {
                    let start = r - (2 - r % 2);
                    let pos = window + r - start;
                    let stop = (start + 4).min(count);
                    append(start, stop)?;
                    if stop - start == 3 {
                        append(1, 2)?;
                    }
                    window += 4;
                    pos
                };
                representatives.push(pos);
                keys.push(key);
                keys.len() - 1
            };
            patterns.push(idx as u8);
        }
        if window >= count {
            return None;
        }
        let preview = format!("{prefix}<tbody>{sample}</tbody>{suffix}");
        Some((
            Rows {
                input: self.source,
                file,
                row_paint: self.row_paint,
                cols,
                count,
                patterns,
                representatives,
                window,
                footer: foot,
                following,
                ..Default::default()
            },
            preview,
        ))
    }
}

impl<'a> Rows<'a> {
    // Plan in the same stitched coordinate space for the preview and the
    // final replay. This is independent of drawing and never shapes a cell.
    #[allow(clippy::too_many_arguments)]
    fn cut_rows(
        cuts: &mut Vec<Cut>, max_frames: usize, doc: &HtmlDocument, header: &pages::RepeatingTableHeader,
        base: &Fragment, count: usize, origin: f32, first: f32, height: f32,
        capacity: f32, reserve: f32, footer: bool,
    ) -> Option<(Vec<(u32, f32)>, Vec<Fragment>, f32)> {
        let band = header.band_height_px;
        let snap = |y: f32| (origin + y).round() - origin.round();
        let mut start = Cut {
            start: 0,
            raw: first,
            snap: header.body_origin_px,
            top: base.y.to_f32(),
        };
        let mut bands = Vec::new();
        let mut frames = Vec::new();
        let mut raw = first;
        // Keep the same sequence of f32 additions as the table solver.
        // A multiply by row number can move a half-pixel at the next cut.
        for i in 0..count {
            let next = raw + height;
            let y = snap(raw);
            let bottom = snap(next);
            if start.top + (y - start.snap) + (bottom - y) > capacity - band - reserve {
                if start.start == i {
                    return None;
                }
                let mut f = base.clone();
                f.page_index = frames.len() as u32;
                f.y = start.top.as_px();
                f.height = (y - start.snap + band + reserve).as_px();
                bands.push((f.page_index, start.top));
                frames.push(f);
                cuts.push(start);
                if frames.len() == max_frames {
                    return Some((bands, frames, raw));
                }
                start = Cut {
                    start: i,
                    raw,
                    snap: y,
                    top: 0.,
                };
            }
            raw = next;
        }
        let mut f = base.clone();
        f.page_index = frames.len() as u32;
        f.y = start.top.as_px();
        f.height = (snap(raw) - start.snap
            + band
            + if footer {
                reserve
            } else {
                header.trailing_edge(doc)
            })
        .as_px();
        bands.push((f.page_index, start.top));
        frames.push(f);
        cuts.push(start);
        Some((bands, frames, raw))
    }

    // Conversion decides border ownership and paragraph snapping based on
    // header repetition. When the sample fits on one sheet, expose the real
    // continuation before conversion. Full cell validation still happens in
    // prepare(), before any output. Other flows keep the extended preview.
    pub fn project_header(
        &self, doc: &HtmlDocument, capacity: f32, geometry: &mut PaginationGeometryTable,
    ) -> Option<()> {
        if self.footer || self.following { return None; }
        let table_id = *geometry.keys().find(|&&id|
            doc.get_node(id).is_some_and(|n| n.flags.is_table_root()))?;
        let table = geometry.get(&table_id)?;
        let [base] = table.fragments.as_slice() else { return None };
        if base.page_index != 0 { return None; }
        let header = pages::repeating_table_header(doc, table_id, 1)?;
        if header.header_cell_ids.len() != self.cols
            || header.body_cell_ids.len() != self.cols * self.window
        {
            return None;
        }
        let first = doc.get_node(*header.body_cell_ids.first()?)?.unrounded_layout;
        if !(first.size.height >= 1. && first.size.height < capacity - header.band_height_px) {
            return None;
        }
        let mut y = doc.print_offset.1;
        let mut chain = Vec::new();
        let mut parent = Some(table_id);
        while let Some(n) = parent.and_then(|id| doc.get_node(id)) {
            chain.push(n.unrounded_layout.location.y);
            parent = n.layout_parent.get();
        }
        for value in chain.into_iter().rev() {
            y += (value * 64.).trunc() / 64.;
        }
        let top = base.y.to_f32();
        // Only the first continuation is needed to resolve the header.
        // Avoid retaining an extra copy of thousands of page records.
        let (bands, frames, _) = Self::cut_rows(
            &mut Vec::new(), 2, doc, &header, base, self.count, y, first.location.y,
            first.size.height, capacity, 0., false,
        )?;
        if frames.len() < 2 || frames.len() > crate::MAX_PAGES as usize
            || frames.len() * self.cols > crate::MAX_SUBTREE_PAGE_FRAGMENTS
        { return None; }
        let mut template = PaginationGeometryTable::new();
        for &id in &header.header_cell_ids {
            let g = geometry.get(&id)?;
            if !matches!(g.fragments.as_slice(), [f] if f.page_index == 0) { return None; }
            template.insert(id, g.clone());
        }
        for id in &header.header_cell_ids { geometry.remove(id); }
        let mut budget = crate::MAX_SUBTREE_PAGE_FRAGMENTS;
        pages::append_repeated_header_fragments(geometry, &template, &bands, top, &mut budget);
        geometry.get_mut(&table_id)?.fragments = frames;
        Some(())
    }

    pub fn prepare(
        &mut self,
        geometry: &mut PaginationGeometryTable,
        draw: &mut Drawables,
        flow: &mut RunningElementStore,
        assets: Option<&crate::AssetBundle>,
    ) -> Option<()> {
        let (doc, capacity) = self.workspace.as_ref()?;
        if (self.row_paint && (flow.paged_js || self.following || self.footer))
            || flow.continuation_height.is_some()
            || flow.baseline_phase.windows(2).any(|w| w[0] != w[1])
            || !flow.named_heights.is_empty()
            || flow.node_ids().next().is_some()
            || draw.print_origin_x != 0.
            || draw.tables.len() != 1
        {
            return None;
        }
        let (&table_id, entry) = draw.tables.iter().next()?;
        let node = doc.get_node(table_id)?;
        let SpecialElementData::TableRoot(context) = &node.element_data()?.special_data else {
            return None;
        };
        let auto = context.print_intrinsic_columns()?;
        let header = pages::repeating_table_header(doc, table_id, 1)?;
        let footer = pages::repeating_footer(doc, &header, None, *capacity);
        if self.footer != footer.is_some() {
            return None;
        }
        let ids = footer
            .as_ref()
            .map_or(header.body_cell_ids.as_slice(), |f| f.body);
        let reserve = footer.as_ref().map_or(0., |f| f.reserve);
        self.first_cell = *ids.first()?;
        let cols = self.cols;
        let window = self.window;
        if ids.len() != window * cols
            || header.header_cell_ids.len() != cols
            || entry.style.has_overflow_clip()
            || entry.style.background_color.is_some()
            || !entry.style.background_layers.is_empty()
        {
            return None;
        }
        let table = geometry.get(&table_id)?;
        if table.fragments.len() < 2 || table.fragments[0].page_index != 0 {
            self.needs_more_rows = table.fragments.len() == 1 && table.fragments[0].page_index == 0;
            return None;
        }
        let base = table.fragments[0].clone();
        let mut parent = Some(table_id);
        let mut offset = doc.print_offset;
        let mut chain = vec![];
        while let Some(n) = parent.and_then(|id| doc.get_node(id)) {
            if n.unrounded_layout.padding.top != 0. || draw.transforms.contains_key(&n.id) {
                return None;
            }
            chain.push(n.unrounded_layout.location);
            parent = n.layout_parent.get();
        }
        for p in chain.iter().rev() {
            offset.0 += (p.x * 64.).trunc() / 64.;
            offset.1 += (p.y * 64.).trunc() / 64.;
        }
        self.origin = offset;
        let first = doc.get_node(ids[0])?.unrounded_layout;
        self.first = first.location.y;
        self.height = first.size.height;
        self.band = header.band_height_px;
        if !(self.height >= 1.
            && self.height * 64. == (self.height * 64.).trunc()
            && self.height < *capacity - self.band)
        {
            return None;
        }
        let mut limits = vec![(0f32, 0f32); cols];
        let mut raw = self.first;
        for (r, row) in ids.chunks_exact(cols).enumerate() {
            for (col, &id) in row.iter().enumerate() {
                let cell = doc.get_node(id)?;
                let l = cell.unrounded_layout;
                let empty = cell.children.is_empty();
                let t = cell.element_data()?.inline_layout_data.as_ref();
                let b = draw.block_styles.get(&id)?;
                if cell.before.is_some()
                    || cell.after.is_some()
                    || (!empty
                        && t.is_none_or(|t| {
                            t.layout.len() != 1 || t.layout.is_rtl() || t.layout.styles().len() != 1
                        }))
                    || l.location.y != raw
                    || l.size.height != self.height
                    || b.style.rule_segments.is_some()
                    || b.style.has_overflow_clip()
                    || b.style
                        .collapsed_borders
                        .is_none_or(|e| e[1].0.to_f32() != 0. || e[3].0.to_f32() != 0.)
                    || !b.style.background_layers.is_empty()
                    || b.style.table_backgrounds.as_ref().is_some_and(|parts| {
                        parts
                            .iter()
                            .any(|part| !part.paint.background_layers.is_empty())
                    })
                    || cell.final_layout.location.y != (offset.1 + raw).round() - offset.1.round()
                {
                    return None;
                }
                let mut height = 0.;
                let mut baseline = 0.;
                if !empty {
                    let t = t?;
                    let cw = t.layout.calculate_content_widths();
                    // Match shape_print_cell's treatment of nowrap overflow.
                    let available = l.size.width
                        - ((l.padding.left + l.border.left) + (l.padding.right + l.border.right));
                    if cw.max > available {
                        return None;
                    }
                    limits[col].0 = limits[col].0.max(cw.min);
                    limits[col].1 = limits[col].1.max(cw.max);
                    height = t.layout.height();
                    baseline = t.layout.lines().next()?.metrics().baseline;
                }
                if self.representatives.get(self.slots.len() / cols) == Some(&r) {
                    self.slots.push(Slot {
                        id,
                        x: (base.x.to_f32() + cell.final_layout.location.x),
                        width: cell.final_layout.size.width,
                        height,
                        baseline,
                        // A single-line slot has one computed vertical-align,
                        // content height and raw box for the whole stream.
                        middle: crate::convert::inline_root::cell_middle(cell, None, height),
                        empty: empty.then(|| {
                            // Empty cells reuse a block from the paginated preview.
                            // Only the final representative owns a table-end rule.
                            // Replay closes each actual page in close_row_edge.
                            let mut block = Box::new(b.clone());
                            if r + 1 < window {
                                if let Some(edges) = &mut block.style.collapsed_borders {
                                    edges[2].1 = false;
                                }
                                block.style.trim_fragment_end = false;
                            }
                            block
                        }),
                        backgrounds: b.style.table_backgrounds.clone(),
                        limits: None,
                        prepared: None,
                        seen: [0; 512],
                        figures: Figures::default(),
                        solid: None,
                        first: None,
                        cache: HashMap::new(),
                    });
                }
            }
            raw += self.height;
        }
        if self.slots.len() != self.representatives.len() * cols {
            return None;
        }
        if auto {
            for (i, s) in self.slots.iter_mut().enumerate() {
                s.limits = Some(limits[i % cols]);
            }
        }
        let (bands, frames, raw) = Self::cut_rows(
            &mut self.pages, crate::MAX_PAGES as usize + 1, doc, &header, &base, self.count, offset.1, self.first,
            self.height, *capacity, reserve, self.footer,
        )?;
        if frames.len() < table.fragments.len()
            || frames.len() * cols > crate::MAX_SUBTREE_PAGE_FRAGMENTS
        {
            return None;
        }
        // Cross-check all completed preview pages against the general
        // fragmenter before replacing its shortened final fragment.
        for (old, new) in table.fragments[..table.fragments.len() - 1]
            .iter()
            .zip(&frames)
        {
            if old.page_index != new.page_index
                || old.x != new.x
                || old.y != new.y
                || old.height != new.height
            {
                return None;
            }
        }
        if frames.len() > crate::MAX_PAGES as usize {
            return None;
        }
        if let Some(&phase) = flow.baseline_phase.first() {
            flow.baseline_phase.resize(frames.len(), phase)
        }
        let old = table.fragments.last()?.clone();
        let new = frames.last()?;
        if self.following || self.footer {
            let last = doc.get_node(*ids.last()?)?.unrounded_layout;
            let diff = raw - (last.location.y + last.size.height);
            if diff.fract() != 0. {
                return None;
            }
        }
        if self.following {
            let last_cell = *header.body_cell_ids.last()?;
            let shift =
                new.y.to_f32() + new.height.to_f32() - (old.y.to_f32() + old.height.to_f32());
            let mut moved = 0;
            for (&id, g) in geometry.iter_mut().filter(|(id, _)| **id > last_cell) {
                let [f] = g.fragments.as_mut_slice() else {
                    return None;
                };
                if f.page_index != old.page_index
                    || f.y.to_f32() < old.y.to_f32() + old.height.to_f32()
                    || f.y.to_f32() + shift + f.height.to_f32() > *capacity
                    || !draw.paragraphs.contains_key(&id)
                    || shift.fract() != 0.
                {
                    return None;
                }
                f.page_index = new.page_index;
                f.y = (f.y.to_f32() + shift).as_px();
                // A following paragraph inherits the end of the resumed
                // row, not the preview's last row or the snapped frame.
                if let Some((parent, _, end, _)) = draw.continued_table_end {
                    let last = doc.get_node(*ids.last()?)?;
                    let half = last.collapsed_borders.as_ref()?[2].0 * 0.5;
                    let local_end = self.first + (raw - self.pages.last()?.raw) + half;
                    draw.continued_table_end = Some((parent, new.page_index, end, local_end));
                    let mut ctx = cell_context(flow, assets);
                    ctx.pagination_geometry.insert(id, g.clone());
                    let lines = std::mem::take(&mut draw.paragraphs.get_mut(&id)?.lines);
                    let para = crate::convert::inline_root::extract_into(
                        doc,
                        doc.get_node(id)?,
                        &mut ctx,
                        1,
                        draw,
                        lines,
                    )?;
                    draw.paragraphs.get_mut(&id)?.lines = para.lines;
                }
                moved += 1;
            }
            if moved != 1 {
                return None;
            }
        }
        if let Some(footer) = footer {
            if frames.len() * footer.cells.len() > crate::MAX_SUBTREE_PAGE_FRAGMENTS {
                return None;
            }
            for &id in footer.cells {
                let g = geometry.get_mut(&id)?;
                if !g.is_repeat || g.fragments.len() < 2 {
                    return None;
                }
                let first = g.fragments[0].clone();
                let first_end = frames[0].y.to_f32() + frames[0].height.to_f32();
                g.fragments = frames
                    .iter()
                    .map(|frame| {
                        let mut f = first.clone();
                        f.page_index = frame.page_index;
                        f.y = (frame.y.to_f32()
                            + frame.height.to_f32()
                            + (first.y.to_f32() - first_end))
                            .as_px();
                        f
                    })
                    .collect();
            }
        }
        let mut template = PaginationGeometryTable::new();
        for id in &header.header_cell_ids {
            let mut g = geometry.remove(id)?;
            if !g.is_repeat {
                return None;
            }
            g.fragments.truncate(1);
            template.insert(*id, g);
        }
        let mut budget = crate::MAX_SUBTREE_PAGE_FRAGMENTS;
        pages::append_repeated_header_fragments(
            geometry,
            &template,
            &bands,
            base.y.to_f32(),
            &mut budget,
        );
        geometry.get_mut(&table_id)?.fragments = frames;
        // The original body only establishes tracks and representative
        // styles. The replay workspace owns the actual drawables. Release
        // the preview now so it does not overlap the compressed pages.
        let mut body = vec![false; *ids.iter().max()? + 1];
        for &id in ids {
            geometry.remove(&id)?;
            body[id] = true;
        }
        draw.block_styles.discard_preview(&body);
        draw.paragraphs.discard_preview(&body);
        for s in &self.slots {
            body[s.id] = false;
        }
        let (doc, _) = self.workspace.as_mut()?;
        for &id in ids {
            if body[id] {
                doc.get_node_mut(id)?.element_data_mut()?.inline_layout_data = None;
            }
        }
        Some(())
    }
    /// Rows with wider text than the preview measured, by nominal advances.
    /// This only proposes preview rows. Replay still checks shaped widths.
    pub fn wider_rows(&mut self) -> Vec<usize> {
        // prepare() installs limits for every slot only for automatic tracks.
        // Fixed and fully prescribed widths need no additional text pass.
        if self.slots.first().is_none_or(|s| s.limits.is_none()) {
            return Vec::new();
        }
        use skrifa::MetadataProvider;
        let Some((doc, _)) = self.workspace.as_ref() else { return Vec::new() };
        struct Face<'a> {
            ascii: [f32; 128],
            map: skrifa::charmap::Charmap<'a>,
            metrics: skrifa::metrics::GlyphMetrics<'a>,
            limits: (f32, f32),
        }
        let fonts: Vec<_> = self.slots.iter().map(|s| {
            let limits = s.limits?;
            let text = doc.get_node(s.id)?.element_data()?.inline_layout_data.as_ref()?;
            let line = text.layout.lines().next()?;
            let run = line.runs().next()?;
            Some((run.font().clone(), run.font_size(), limits))
        }).collect();
        let faces: Vec<Option<Face<'_>>> = fonts.iter().map(|entry| {
            let (font, size, limits) = entry.as_ref()?;
            let (size, limits) = (*size, *limits);
            let face = skrifa::FontRef::from_index(font.data.as_ref(), font.index).ok()?;
            let map = face.charmap();
            let metrics = face.glyph_metrics(skrifa::instance::Size::new(size), skrifa::instance::LocationRef::default());
            let mut ascii = [0.; 128];
            for (i, w) in ascii.iter_mut().enumerate().skip(32) {
                *w = map.map(i as u32).and_then(|g| metrics.advance_width(g)).unwrap_or(0.);
            }
            Some(Face { ascii, map, metrics, limits })
        }).collect();
        // Widest line and widest word of each column.
        let mut best = vec![[(0f32, usize::MAX); 2]; self.cols];
        let mut first = 0;
        while first < self.count {
            let (mut input, end) = if let Some(file) = &mut self.file {
                let end = file.end(first);
                let Some(text) = file.rows(first, end) else { return Vec::new() };
                (text, end)
            } else {
                (self.input, self.count)
            };
            for row in first..end {
                let Some((_, rest)) = input.split_once('>') else { return Vec::new() };
                input = rest;
                let pattern = self.patterns[row] as usize * self.cols;
                for col in 0..self.cols {
                    let Some(i) = input.find('>') else { return Vec::new() };
                    let text = &input[i + 1..];
                    let Some(end) = text.find('<') else { return Vec::new() };
                    input = &text[end..];
                    input = input.strip_prefix("</td>").unwrap_or(input);
                    let Some(face) = &faces[pattern + col] else { continue };
                    let raw = text[..end].trim_end_matches([' ', '\n', '\t', '\r']);
                    let decoded = if raw.contains('&') { decoded(raw) } else { Some(raw.into()) };
                    let Some(value) = decoded else { return Vec::new() };
                    let (mut line, mut word, mut widest) = (0f32, 0f32, 0f32);
                    for ch in value.chars() {
                        let w = if (ch as usize) < 128 { face.ascii[ch as usize] } else {
                            face.map.map(ch).and_then(|g| face.metrics.advance_width(g)).unwrap_or(0.)
                        };
                        line += w;
                        if ch == ' ' || ch == '-' { widest = widest.max(word); word = 0.; } else { word += w; }
                    }
                    widest = widest.max(word);
                    for (slot, (w, limit)) in best[col].iter_mut().zip([(line, face.limits.1), (widest, face.limits.0)]) {
                        if w > slot.0 && w > limit { *slot = (w, row); }
                    }
                }
                optional(&mut input, "</tr>");
            }
            first = end;
        }
        let mut rows: Vec<usize> = best.iter().flatten().map(|b| b.1)
            .filter(|r| *r != usize::MAX).collect();
        rows.sort_unstable();
        rows.dedup();
        rows
    }

    pub fn paint(
        &mut self,
        page: usize,
        canvas: &mut crate::draw_primitives::Canvas<'_, '_>,
        left: f32,
        top: f32,
        flow: &RunningElementStore,
        assets: Option<&crate::AssetBundle>,
    ) -> crate::error::Result<()> {
        self.page(page, canvas, left, top, flow, assets)
            .ok_or_else(|| crate::error::Error::PdfGeneration("Cell needs general layout".into()))
    }

    fn page(
        &mut self,
        page: usize,
        canvas: &mut crate::draw_primitives::Canvas<'_, '_>,
        left: f32,
        top: f32,
        flow: &RunningElementStore,
        assets: Option<&crate::AssetBundle>,
    ) -> Option<()> {
        let cut = self.pages.get(page)?;
        let end = self.pages.get(page + 1).map_or(self.count, |c| c.start);
        let mut ctx = cell_context(flow, assets);
        let (doc, _) = self.workspace.as_mut()?;
        let mut out = if let Some(out) = self.paint_templates.take() {
            out
        } else {
            let mut out = Box::new(Drawables::new());
            let max_id = self.slots.iter().map(|s| s.id).max()?;
            out.block_styles.index_nodes(max_id + 1);
            out.paragraphs.index_nodes(max_id + 1);
            out
        };
        ctx.pagination_geometry = std::mem::take(&mut self.cell_geometry);
        ctx.font_cache = std::mem::take(&mut self.fonts);
        let mut raw = cut.raw;
        let cols = self.cols;
        // Across all resolved patterns and columns, keep at most 2,048
        // small runs. A unique long ledger cannot grow the cache per row.
        let cache_limit = (2048 / self.slots.len()).clamp(1, 384);
        let native = !self.row_paint && canvas.surface.has_page_clip();
        let resumed = page > 0 && native;
        let phase = flow.baseline_phase.get(page).copied().unwrap_or(0.);
        let print_y = doc.print_offset.1;
        let from_file = self.file.is_some();
        let mut input = match &mut self.file {
            Some(file) => file.rows(cut.start, end)?,
            None => self.input,
        };
        // Like the initial scan, keep the previous complete opening tag for
        // each column. Borrow only from this page's immutable input window.
        let mut openings = ["<td>"; 32];
        let openings = openings.get_mut(..cols)?;
        for row in cut.start..end {
            // Admission checked the unrounded block position and height
            // for every cell. Snap this shared extent just once per row.
            let local = self.first + (raw - cut.raw);
            // Unpainted cells can share one snap even without a page clip.
            // Keep the stitched origin in this case, just like a cache miss.
            let can_replay = page > 0 && !self.row_paint && row + 1 < end;
            let (cell_y, parent_y) = if resumed {
                (local, print_y)
            } else {
                (raw, self.origin.1)
            };
            let page_y = |y| if resumed { y } else { cut.top + (y - cut.snap) + self.band };
            // The source is immutable. Attribute syntax and column counts
            // were validated when the pattern index was constructed.
            input = input.split_once('>')?.1;
            let pattern = self.patterns[row] as usize;
            let slots = &mut self.slots[pattern * cols..(pattern + 1) * cols];
            let first_id = slots[0].id;
            let common = if can_replay {
                let n = doc.get_node_mut(first_id)?;
                n.unrounded_layout.location.y = cell_y;
                let raw = &n.unrounded_layout;
                taffy::compute::resnap_leaf_y(&mut n.final_layout, raw, parent_y);
                let snapped = &n.final_layout;
                let iy = (snapped.border.top + snapped.padding.top)
                    .as_px()
                    .in_pt()
                    .to_f32();
                let y = page_y(snapped.location.y);
                let y_pt = top + y.as_px().in_pt().to_f32();
                let dy = local - y;
                Some((
                    (raw.padding.top, raw.border.top),
                    y_pt,
                    snapped.size.height.as_px().in_pt().to_f32(),
                    y_pt + iy,
                    dy + (print_y - print_y.round()),
                    crate::convert::inline_root::cell_row_baseline(n, dy, phase, y),
                ))
            } else {
                None
            };
            for (s, opening) in slots.iter_mut().zip(openings.iter_mut()) {
                let mut bytes = [0u8; 64];
                let (value, pattern, numeric) = replay_cell(&mut input, opening, &mut bytes)?;
                let value = value.as_ref();
                // A figure in an adjusted pair is part of the pattern.
                let held = if numeric { s.figures.held(value) } else { Some(0) };
                mark_held(pattern, held.unwrap_or(0), value);
                let pattern = &*pattern;
                let id = s.id;
                if value.is_empty() != s.empty.is_some() {
                    return None;
                }
                let mut cacheable = false;
                let mut hit = None;
                if page > 0 && !pattern.is_empty() {
                    // The first admitted pattern often covers an entire
                    // numeric column. Compare its full key before hashing.
                    let available = s.cache.len() + usize::from(s.first.is_some()) < cache_limit;
                    let first = s
                        .first
                        .as_deref_mut()
                        .filter(|(key, _)| key.as_ref() == pattern);
                    let cached = match first {
                        Some((_, ink)) => Some(ink),
                        None => s.cache.get_mut(pattern),
                    };
                    if let Some(ink) = cached {
                        cacheable = true;
                        if canvas.tag_collector.is_none()
                            && !canvas.in_marked_content
                            && (!numeric || (held.is_some() && ink.text.bind_digits(value, &s.figures.seen)))
                        {
                            hit = Some(ink);
                        }
                    } else {
                        use std::hash::{DefaultHasher, Hasher};
                        // Fingerprints are admission hints only. Hits always
                        // require exact equality of the normalized byte string.
                        // Make admission independent of the map's random seed.
                        // The map itself still uses collision-resistant keying.
                        let mut hasher = DefaultHasher::new();
                        hasher.write(pattern);
                        let hash = hasher.finish();
                        let index = hash as usize % s.seen.len();
                        let fingerprint = ((hash >> 32) as u16).max(1);
                        let repeated = s.seen[index] == fingerprint;
                        s.seen[index] = fingerprint;
                        cacheable = repeated && available;
                    }
                }
                if let (Some((insets, y_pt, height, text_top, paint_dy, row_baseline)), Some(plan), Some(ink)) =
                    (common, &s.solid, hit.as_deref())
                    && plan.top == insets
                {
                    let x = left + s.x.as_px().in_pt().to_f32();
                    plan.paint(canvas, x, y_pt, height, paint_dy);
                    let baseline = row_baseline.offset(s.baseline, s.middle);
                    let pt = krilla::geom::Point::from_xy(
                        x + plan.inset + ink.dx,
                        text_top + baseline.to_f32(),
                    );
                    canvas
                        .surface
                        .draw_positioned_text(pt, &ink.text, value, ink.color);
                    continue;
                }
                if hit.is_none() && !value.is_empty() {
                    let text = checked_line(
                        doc,
                        id,
                        &mut s.prepared,
                        s.height,
                        s.baseline,
                        s.limits,
                        value,
                    );
                    let Some(text) = text else {
                        self.overflow = Some(row);
                        return None;
                    };
                    **doc
                        .get_node_mut(id)?
                        .element_data_mut()?
                        .inline_layout_data
                        .as_mut()? = text;
                }
                let node = doc.get_node_mut(id)?;
                node.unrounded_layout.location.y = cell_y;
                // A hit replays the already shaped line and paints the cell
                // directly. No child layout or horizontal metric is consumed
                // afresh. A miss still performs full subtree rounding.
                let l = if hit.is_some() {
                    taffy::compute::resnap_leaf_y(
                        &mut node.final_layout,
                        &node.unrounded_layout,
                        parent_y,
                    );
                    node.final_layout
                } else {
                    taffy::round_layout_at(&mut **doc, id.into(), self.origin.0, parent_y);
                    doc.get_node(id)?.final_layout
                };
                let y = page_y(l.location.y);
                let dy = local - y;
                let f = Fragment {
                    page_index: page as u32,
                    x: s.x.as_px(),
                    y: y.as_px(),
                    width: s.width.as_px(),
                    height: l.size.height.as_px(),
                };
                if hit.is_none() {
                    let g = ctx
                        .pagination_geometry
                        .entry(id)
                        .or_insert_with(PaginationGeometry::default);
                    g.fragments.clear();
                    g.fragments.push(f.clone());
                    if page > 0 {
                        out.cell_y.insert(id, dy);
                    }
                }
                // A slot has one immutable computed style. Only box metrics,
                // physical edge phases and glyph positions depend on this row.
                if let Some(empty) = s.empty.as_deref() {
                    if !out.block_styles.contains_key(&id) {
                        out.block_styles.insert(id, empty.clone());
                    }
                }
                if let Some(block) = out.block_styles.get_mut(&id) {
                    let node = doc.get_node(id)?;
                    crate::convert::style::refresh_box_metrics(&mut block.style, node);
                    block.layout_size.as_mut()?.height = l.size.height.as_px().in_pt();
                    if s.empty.is_none() && hit.is_none() {
                        let lines = std::mem::take(&mut out.paragraphs.get_mut(&id)?.lines);
                        let para = crate::convert::inline_root::extract_into(
                            doc, node, &mut ctx, 1, &mut out, lines,
                        )?;
                        out.paragraphs.get_mut(&id)?.lines = para.lines;
                    }
                } else if !crate::convert::inline_root::try_convert(doc, id, &mut ctx, 1, &mut out)
                {
                    return None;
                }
                // Row/group paint is attached by table conversion, outside
                // the inline cell converter. Solid layers survive replay.
                if let Some(parts) = s.backgrounds.take() {
                    out.block_styles.get_mut(&id)?.style.table_backgrounds = Some(parts);
                }
                if hit.is_some() {
                    // No side rules, joined corners, row spans or split cells
                    // are admitted. The horizontal phase is invariant.
                    let style = &mut out.block_styles.get_mut(&id)?.style;
                    crate::convert::table::vertical_edges(
                        style,
                        dy,
                        doc.print_offset.1,
                        self.height,
                        l.size.height,
                    );
                } else {
                    crate::convert::table::finish_cell(
                        doc,
                        doc.get_node(id)?,
                        &ctx,
                        &mut out,
                        false,
                    );
                }
                // The streamed cells have no perpendicular border to join.
                // Horizontal rules end on the same snapped column edges as
                // the background, with no half-border extension.
                if native {
                    let style = &mut out.block_styles.get_mut(&id)?.style;
                    style.edge_delta[3] = 0.;
                    style.edge_delta[1] = -0.75;
                }
                // A page's closing rule must never leak into the next use.
                let restore = if row + 1 == end && end < self.count {
                    let style = &mut out.block_styles.get_mut(&id)?.style;
                    let original = (style.collapsed_borders, style.trim_fragment_end);
                    crate::convert::table::close_row_edge(style);
                    Some(original)
                } else {
                    None
                };
                let x = left + f.x.in_pt().to_f32();
                let y_pt = top + f.y.in_pt().to_f32();
                if let Some(ink) = hit {
                    let block = out.block_styles.get(&id)?;
                    crate::render::draw_block_inner_paint(canvas, block, x, y_pt, &f, false);
                    let (ix, iy) = block.style.content_inset();

                    let baseline = crate::convert::inline_root::cell_baseline(
                        doc.get_node(id)?,
                        s.baseline,
                        s.middle,
                        dy,
                        phase,
                        y,
                    );
                    let pt = krilla::geom::Point::from_xy(
                        x + ix + ink.dx,
                        y_pt + iy + baseline.to_f32(),
                    );
                    canvas
                        .surface
                        .draw_positioned_text(pt, &ink.text, value, ink.color);
                } else {
                    let g = ctx.pagination_geometry.get(&id)?;
                    crate::render::dispatch_fragment(
                        canvas,
                        id,
                        g,
                        &f,
                        x,
                        y_pt,
                        &out,
                        &ctx.pagination_geometry,
                        left,
                        top,
                        page as u32,
                    );
                    if cacheable
                        && !canvas.in_marked_content
                        && canvas.tag_collector.is_none()
                        && let Some(p) = out.paragraphs.get(&id)
                        && p.visible
                        && p.sideways.is_none()
                        && out.block_styles.get(&id)?.opacity == 1.
                        && let [line] = p.lines.as_slice()
                        && let [LineItem::Text(run)] = line.items.as_slice()
                        && run.text.as_ref() == value
                        && run.link.is_none()
                        && !run.synthetic_italic
                        && run.color[3] == 255
                        && matches!(run.decoration.paint, crate::paragraph::InlinePaint::None)
                        && run.decoration.line.is_none()
                        && (!numeric || s.figures.observe(run, held))
                        && let Some(font) =
                            crate::paragraph::print_font(&run.font_data, run.font_index)
                        && let Some(mut text) = krilla::surface::PositionedText::new(
                            font,
                            run.font_size.to_f32(),
                            &run.glyphs,
                            value,
                        )
                    {
                        if can_replay && s.solid.is_none() {
                            s.solid = SolidCell::new(
                                out.block_styles.get(&id)?,
                                &doc.get_node(id)?.unrounded_layout,
                            ).filter(|p| resumed || (p.fill.is_none() && p.rule.is_none()));
                        }
                        text.hold_digits(held.unwrap_or(0));
                        let [r, g, b, _] = run.color;
                        let new_ink = || Ink {
                            dx: run.x_offset.to_f32(),
                            color: krilla::color::rgb::Color::new(r, g, b),
                            text,
                        };
                        if s.first.is_none() {
                            s.first = Some(Box::new((pattern.into(), new_ink())));
                        } else if !s.first.as_ref().is_some_and(|e| e.0.as_ref() == pattern) {
                            s.cache.entry(pattern.to_vec()).or_insert_with(new_ink);
                        }
                    }
                }
                if let Some((edges, trim)) = restore {
                    let style = &mut out.block_styles.get_mut(&id)?.style;
                    style.collapsed_borders = edges;
                    style.trim_fragment_end = trim;
                }
            }
            optional(&mut input, "</tr>");
            self.painted += 1;
            raw += self.height;
        }
        if !from_file {
            self.input = &self.input[self.input.len() - input.len()..];
        } else if !input.is_empty() {
            return None;
        }
        self.paint_templates = Some(out);
        self.cell_geometry = ctx.pagination_geometry;
        self.fonts = ctx.font_cache;
        Some(())
    }
    pub fn complete(&mut self) -> crate::error::Result<()> {
        self.workspace.take();
        self.paint_templates.take();
        self.cell_geometry.clear();
        self.fonts.clear();
        self.slots = Vec::new();
        self.pages = Vec::new();
        if self.painted != self.count {
            return Err(crate::error::Error::PdfGeneration(
                "Cell needs general layout".into(),
            ));
        }
        Ok(())
    }
}

// Reuse registered font storage just like initial conversion. Without the
// bundle, replay treats each registered face as a system fallback and
// copies the font program into each worker's thread-local face cache.
fn cell_context<'a>(flow: &'a RunningElementStore, assets: Option<&'a crate::AssetBundle>) -> ConvertContext<'a> {
    ConvertContext {
        running_store: flow,
        assets,
        font_cache: Default::default(),
        string_set_by_node: Default::default(),
        counter_ops_by_node: Default::default(),
        bookmark_by_node: Default::default(),
        column_styles: Default::default(),
        multicol_geometry: Default::default(),
        pagination_geometry: Default::default(),
        link_cache: Default::default(),
        viewport_size_px: None,
    }
}

// The preview is a sizing proposal. Every new value must still fit its
// resolved slot and preserve the strut and intrinsic width envelope.
fn checked_line(
    doc: &mut HtmlDocument,
    id: usize,
    prepared: &mut Option<parley::PlainStyle<blitz_dom::node::TextBrush>>,
    height: f32,
    baseline: f32,
    limits: Option<(f32, f32)>,
    value: &str,
) -> Option<blitz_dom::node::TextLayout> {
    let mut text = doc.shape_print_cell(id, value, prepared)?;
    if text.layout.height() != height || text.layout.lines().next()?.metrics().baseline != baseline
    {
        return None;
    }
    if limits.is_some_and(|(min, max)| {
        let widths = text.content_widths();
        widths.min > min || widths.max > max
    }) {
        return None;
    }
    Some(text)
}

// The scanner already validated these immutable, single-text cells.
// On replay collect the exact digit template while locating the end of
// the cell. A literal zero can only mean a digit in this key. Decode
// references before keying them, and never cache a truncated value.
#[inline]
fn replay_cell<'a, 'b>(
    input: &mut &'a str,
    opening: &mut &'a str,
    key: &'b mut [u8; 64],
) -> Option<(std::borrow::Cow<'a, str>, &'b mut [u8], bool)> {
    let text = if let Some(rest) = input.strip_prefix(*opening) {
        rest
    } else {
        let (tag, rest) = input.split_at(input.find('>')? + 1);
        *opening = tag;
        rest
    };
    let mut numeric = false;
    for (i, (slot, byte)) in key.iter_mut().zip(text.bytes()).enumerate() {
        if byte == b'<' {
            let (value, rest) = text.split_at(i);
            let (value, rest) = match rest.strip_prefix("</td>") {
                Some(rest) => (value, rest),
                None => (value.trim_end_matches([' ', '\n', '\t', '\r']), rest),
            };
            *input = rest;
            return Some((value.into(), &mut key[..value.len()], numeric));
        }
        if byte == b'&' {
            break;
        }
        let digit = byte.is_ascii_digit();
        numeric |= digit;
        *slot = if digit { b'0' } else { byte };
    }
    let (raw, rest) = text.split_at(text.find('<')?);
    let (raw, rest) = match rest.strip_prefix("</td>") {
        Some(rest) => (raw, rest),
        None => (raw.trim_end_matches([' ', '\n', '\t', '\r']), rest),
    };
    *input = rest;
    let value = decoded(raw)?;
    // The conditional borrow of the key ends with the length check.
    if value.len() > key.len() {
        return Some((value, &mut [], false));
    }
    let pattern = &mut key[..value.len()];
    numeric = false;
    for (slot, byte) in pattern.iter_mut().zip(value.bytes()) {
        let digit = byte.is_ascii_digit();
        numeric |= digit;
        *slot = if digit { b'0' } else { byte };
    }
    Some((value, pattern, numeric))
}

// No UTF-8 text has a continuation byte after a complete character, so a
// held figure can never be mistaken for a normalized one or for source text.
#[inline]
fn mark_held(pattern: &mut [u8], mut held: u64, value: &str) {
    while held != 0 {
        let i = held.trailing_zeros() as usize;
        held &= held - 1;
        pattern[i] = 0x80 | (value.as_bytes()[i] - b'0');
    }
}

// A row borrows this shaped run. Only figure IDs and the page-local
// baseline may change. Pass the current UTF-8 source to the PDF writer.
struct Ink {
    text: krilla::surface::PositionedText,
    dx: f32,
    color: krilla::color::rgb::Color,
}

#[derive(Default)]
struct Figures {
    face: Option<(
        std::sync::Arc<crate::paragraph::FontProgram>,
        u32,
        Option<std::rc::Rc<parley::TabularAlphabet>>,
    )>,
    seen: [Option<(u32, f32)>; 10],
}

impl Figures {
    // The figures whose neighbours move them. None until a run is observed.
    fn held(&self, value: &str) -> Option<u64> {
        self.face.as_ref()?.2.as_ref()?.held(value)
    }

    fn observe(&mut self, run: &ShapedGlyphRun, held: Option<u64>) -> bool {
        let (bytes, index, alphabet) = self.face.get_or_insert_with(|| {
            (
                run.font_data.clone(),
                run.font_index,
                crate::paragraph::tabular_figures(&run.font_data, run.font_index),
            )
        });
        let Some(alphabet) = alphabet else {
            return false;
        };
        if *index != run.font_index
            || !std::sync::Arc::ptr_eq(bytes, &run.font_data)
            || run.glyphs.len() != run.text.chars().count()
        {
            return false;
        }
        // The first run chose its cache key before the face was known.
        let Some(held) = held.or_else(|| alphabet.held(&run.text).filter(|h| *h == 0)) else {
            return false;
        };
        for ((i, ch), g) in run.text.char_indices().zip(&run.glyphs) {
            if !alphabet.matches_template(ch, g.id)
                || g.text_range != (i..i + ch.len_utf8())
                || g.y_offset != 0.
            {
                return false;
            }
            if ch.is_ascii_digit() && held >> i & 1 == 0 {
                if g.x_offset != 0. {
                    return false;
                }
                self.seen[ch as usize - 48] = Some((g.id, g.x_advance));
            }
        }
        true
    }
}

// Drop top-level rules that only name h1 to h6 when the document has none.
fn without_unused_rules<'a>(prefix: &'a str, source: &str) -> std::borrow::Cow<'a, str> {
    let Some(start) = prefix.find("<style>") else { return prefix.into() };
    let Some(end) = prefix[start..].find("</style>").map(|i| i + start) else { return prefix.into() };
    let (css, markup) = (&prefix[start + 7..end], &prefix[end..]);
    if css.contains("/*") || !css.contains('h') { return prefix.into() }
    let no_classes = css.contains('.') && !prefix.to_ascii_lowercase().contains("class")
        && !source.contains('=');
    let mut out = String::with_capacity(css.len());
    let mut rest = css;
    let mut changed = false;
    while let Some(open) = rest.find('{') {
        // Copy a nested block whole. Only flat rules are candidates.
        let mut depth = 0;
        let Some(close) = rest.bytes().enumerate().skip(open).find_map(|(i, b)| {
            match b { b'{' => depth += 1, b'}' => depth -= 1, _ => {} }
            (depth == 0).then_some(i)
        }) else { return prefix.into() };
        let unused = rest[..open].split(',').all(|s| {
            let selector = s.trim();
            if matches!(selector, "header" | "footer") {
                let tag = format!("<{selector}");
                return !prefix.as_bytes().windows(tag.len()).any(|w| w.eq_ignore_ascii_case(tag.as_bytes()));
            }
            if no_classes && selector.strip_prefix('.').is_some_and(|name|
                !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))
            {
                return true;
            }
            let s = selector.as_bytes();
            matches!(s, [b'h', b'1'..=b'6']) && {
                let tag = [b'<', b'h', s[1]];
                !markup.as_bytes().windows(3).any(|w| w.eq_ignore_ascii_case(&tag))
            }
        });
        if unused { changed = true } else { out.push_str(&rest[..=close]) }
        rest = &rest[close + 1..];
    }
    if !changed { return prefix.into() }
    out.push_str(rest);
    format!("{}{}{}", &prefix[..start + 7], out, &prefix[end..]).into()
}
