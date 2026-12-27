//! Small compatibility subset for static, self-contained stylesheets.
//! The Servo backend does not parse :has() or subgrid yet.
use blitz_html::HtmlDocument;
use cssparser::{Parser, ParserInput, Token};
use std::collections::{BTreeMap, BTreeSet};

fn find_edits<'i>(
    parser: &mut Parser<'i, '_>,
    depth: usize,
    edits: &mut Vec<(usize, usize, String)>,
    classes: &mut BTreeSet<String>,
) {
    if depth >= 64 {
        return;
    }
    let mut subgrid = None;
    let mut has_gap = false;
    while !parser.is_exhausted() {
        let before = parser.position().byte_index();
        let Ok(token) = parser.next_including_whitespace_and_comments().cloned() else {
            break;
        };
        match token {
            Token::CurlyBracketBlock => {
                let _ = parser.parse_nested_block::<_, _, ()>(|inner| {
                    find_edits(inner, depth + 1, edits, classes);
                    Ok(())
                });
            }
            Token::Ident(name) if name.eq_ignore_ascii_case("grid-template-rows") => {
                if parser
                    .try_parse(|p| {
                        p.expect_colon()?;
                        p.expect_ident_matching("subgrid")
                    })
                    .is_ok()
                {
                    subgrid = Some((before, parser.position().byte_index()));
                }
            }
            Token::Ident(name)
                if name.eq_ignore_ascii_case("gap") || name.eq_ignore_ascii_case("row-gap") =>
            {
                has_gap = true
            }
            Token::Delim('&') => {
                let start = parser.position().byte_index();
                let class =
                    parser.try_parse(|p| -> Result<String, cssparser::ParseError<'i, ()>> {
                        p.expect_colon()?;
                        p.expect_function_matching("has")?;
                        p.parse_nested_block(|args| {
                            args.expect_delim('.')?;
                            let name = args.expect_ident_cloned()?;
                            if !name
                                .bytes()
                                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
                            {
                                return Err(args.new_custom_error(()));
                            }
                            Ok(name.to_string())
                        })
                    });
                if let Ok(name) = class {
                    edits.push((
                        start,
                        parser.position().byte_index(),
                        format!(r#"[data-fw-descendant~="{name}"]"#),
                    ));
                    classes.insert(name);
                }
            }
            _ => {}
        }
    }
    // Preserve the parent row gutter when the author has not supplied
    // one. This does not implement heterogeneous parent track sizing.
    if let Some((start, end)) = subgrid
        && !has_gap
    {
        edits.push((start, end, "row-gap:inherit".to_string()));
    }
}

pub(crate) fn prepare(doc: &mut HtmlDocument) {
    let mut classes = BTreeSet::new();
    let mut sheets = Vec::new();
    for (_, node) in doc.tree().iter() {
        if !node
            .element_data()
            .is_some_and(|e| e.name.local.as_ref() == "style")
        {
            continue;
        }
        for &id in &node.children {
            let Some(text) = doc.get_node(id).and_then(|n| n.text_data()) else {
                continue;
            };
            let css = &text.content;
            if !css.contains("&:has(") && !css.contains("subgrid") && !css.contains('+') {
                continue;
            }
            let mut edits = Vec::new();
            let mut input = ParserInput::new(css);
            find_edits(&mut Parser::new(&mut input), 0, &mut edits, &mut classes);
            if css.contains('+') { adjacent_rules(css,&mut edits); }
            if edits.is_empty() {
                continue;
            }
            edits.sort_by_key(|e| e.0);
            let mut buf = String::with_capacity(css.len());
            let mut start = 0;
            for (a, b, text) in edits {
                buf.push_str(&css[start..a]);
                buf.push_str(&text);
                start = b;
            }
            buf.push_str(&css[start..]);
            sheets.push((id, buf));
        }
    }
    if sheets.is_empty() {
        return;
    }
    let mut marks = BTreeMap::<usize, BTreeSet<&str>>::new();
    if !classes.is_empty() {
        for (_, node) in doc.tree().iter() {
            let Some(names) = node.attr("class".into()) else {
                continue;
            };
            for name in names
                .split_ascii_whitespace()
                .filter(|n| classes.contains(*n))
            {
                let mut parent = node.parent;
                while let Some(p) = parent.and_then(|id| doc.get_node(id)) {
                    if p.element_data().is_none() || !marks.entry(p.id).or_default().insert(name) {
                        break;
                    }
                    parent = p.parent;
                }
            }
        }
    }
    let marks: Vec<_> = marks
        .into_iter()
        .map(|(id, set)| (id, set.into_iter().collect::<Vec<_>>().join(" ")))
        .collect();
    let mut dom = doc.mutate();
    for (id, text) in sheets {
        dom.set_node_text(id, &text);
    }
    for (id, names) in marks {
        dom.set_attribute(
            id,
            crate::blitz_adapter::make_qual_name("data-fw-descendant"),
            &names,
        );
    }
}
// The generated sheet's adjacent sibling handler attaches one attribute
// to every match. Preserve matching in the original DOM, but use the
// single attribute specificity for simple, static qualified rules.
fn adjacent_rules(css: &str, edits: &mut Vec<(usize, usize, String)>) {
    let mut input = ParserInput::new(css);
    let mut p = Parser::new(&mut input);
    let mut start = 0;
    let mut adjacent = false;
    let mut supported = true;
    while !p.is_exhausted() {
        let end = p.position().byte_index();
        let Ok(t) = p.next_including_whitespace_and_comments().cloned() else {break};
        match t {
            Token::Delim('+') => adjacent = true,
            Token::Ident(_) | Token::WhiteSpace(_) | Token::Comment(_) | Token::IDHash(_)
            | Token::Comma | Token::Delim('.' | '*' | '>') => (),
            Token::CurlyBracketBlock | Token::Semicolon => {
                if adjacent && supported && matches!(t,Token::CurlyBracketBlock) {
                    let selector = css[start..end].trim();
                    edits.push((start,end,format!(":where({selector}):not(:root)")));
                }
                if matches!(t,Token::CurlyBracketBlock) {
                    let _ = p.parse_nested_block::<_,_,()>(|body| {
                        while body.next_including_whitespace_and_comments().is_ok() {}
                        Ok(())
                    });
                }
                start = p.position().byte_index();
                adjacent = false;
                supported = true;
            }
            _ => supported = false,
        }
    }
}
