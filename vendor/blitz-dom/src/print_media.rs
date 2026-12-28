//! Print queries use the default printer area before CSS @page resolution. The
//! containing block and viewport units still use the resolved content area.
//! Evaluate just the sheet-size features on a stylesheet cache miss. Leave
//! media types, boolean combinations and cascade ordering to Stylo.
use crate::document::{BaseDocument, make_device};
use cssparser::{Parser, ParserInput, Token};
use selectors::matching::QuirksMode;
use std::borrow::Cow;
use style::{
    media_queries::{Device, MediaList},
    parser::ParserContext,
    stylesheets::Origin,
};
use style_traits::ParsingMode;

// Letter with zero printer margins at scale 1 in our Playwright profile.
// This input is independent of the author's @page size and margins.
const PAPER: (u32, u32) = (816, 1056);

struct Paper<'a> {
    doc: &'a BaseDocument,
    devices: [Option<Device>; 2],
}

impl Paper<'_> {
    fn matches(&mut self, feature: &str, vertical: bool) -> bool {
        // Servo's media feature table exposes width only. Use its length
        // and comparison machinery for either physical axis.
        let doc = self.doc;
        let device = self.devices[vertical as usize].get_or_insert_with(|| {
            let mut viewport = doc.get_viewport();
            viewport.window_size = if vertical { (PAPER.1, PAPER.0) } else { PAPER };
            make_device(&viewport, doc.font_ctx.clone())
        });
        let url = doc.url.url_extra_data();
        let context = ParserContext::new(
            Origin::Author,
            &url,
            None,
            ParsingMode::DEFAULT,
            QuirksMode::NoQuirks,
            Default::default(),
            None,
            None,
        );
        let mut input = ParserInput::new(feature);
        MediaList::parse(&context, &mut Parser::new(&mut input))
            .evaluate(device, QuirksMode::NoQuirks)
    }
}

fn collect(
    p: &mut Parser<'_, '_>,
    css: &str,
    paper: &mut Paper<'_>,
    edits: &mut Vec<(usize, usize, bool)>,
    depth: usize,
    condition: bool,
) {
    if depth > 96 {
        return;
    }
    let mut media = condition;
    let mut rule_start = true;
    loop {
        let start = p.position().byte_index();
        let Ok(token) = p.next_including_whitespace_and_comments() else {
            break;
        };
        match token {
            Token::Comment(_) | Token::WhiteSpace(_) => continue,
            Token::AtKeyword(name) if rule_start => media = name.eq_ignore_ascii_case("media"),
            Token::Semicolon => {
                media = false;
                rule_start = true;
                continue;
            }
            Token::CurlyBracketBlock => {
                let _: Result<_, cssparser::ParseError<'_, ()>> = p.parse_nested_block(|q| {
                    collect(q, css, paper, edits, depth + 1, false);
                    Ok(())
                });
                media = false;
                rule_start = true;
                continue;
            }
            Token::ParenthesisBlock if media => {
                let mut axis = None;
                let _: Result<_, cssparser::ParseError<'_, ()>> = p.parse_nested_block(|q| {
                    let state = q.state();
                    while let Ok(t) = q.next() {
                        match t {
                            Token::Ident(id) => {
                                let id = id.to_ascii_lowercase();
                                let name = id
                                    .strip_prefix("min-")
                                    .or_else(|| id.strip_prefix("max-"))
                                    .unwrap_or(&id);
                                if matches!(name, "width" | "height") {
                                    axis = Some((name == "height", q.position().byte_index()));
                                }
                                break;
                            }
                            Token::ParenthesisBlock => break,
                            _ => {}
                        }
                    }
                    if axis.is_none() {
                        q.reset(&state);
                        collect(q, css, paper, edits, depth + 1, true);
                    }
                    while q.next().is_ok() {}
                    Ok(())
                });
                if let Some((vertical, end)) = axis {
                    let stop = p.position().byte_index();
                    let matched = if vertical
                        && css
                            .get(end.saturating_sub(6)..end)
                            .is_some_and(|s| s.eq_ignore_ascii_case("height"))
                    {
                        paper.matches(
                            &format!("{}width{}", &css[start..end - 6], &css[end..stop]),
                            true,
                        )
                    } else {
                        paper.matches(&css[start..stop], false)
                    };
                    edits.push((start, stop, matched));
                }
            }
            _ => {}
        }
        rule_start = false;
    }
}

pub(crate) fn resolve<'a>(doc: &BaseDocument, css: &'a str) -> Cow<'a, str> {
    if !css.match_indices('@').any(|(i, _)| {
        css.as_bytes()
            .get(i + 1..i + 6)
            .is_some_and(|s| s.eq_ignore_ascii_case(b"media"))
    }) {
        return Cow::Borrowed(css);
    }
    let mut input = ParserInput::new(css);
    let mut edits = Vec::new();
    collect(
        &mut Parser::new(&mut input),
        css,
        &mut Paper {
            doc,
            devices: [None, None],
        },
        &mut edits,
        0,
        false,
    );
    if edits.is_empty() {
        return Cow::Borrowed(css);
    }
    let mut result = String::with_capacity(css.len());
    let mut pos = 0;
    for (from, to, matched) in edits {
        result.push_str(&css[pos..from]);
        // A print device always has a positive resolution.
        result.push_str(if matched {
            "(min-resolution:0dppx)"
        } else {
            "(max-resolution:0dppx)"
        });
        pos = to;
    }
    result.push_str(&css[pos..]);
    result.into()
}
