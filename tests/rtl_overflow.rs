mod support;
use foliwarp::{AssetBundle, render};

#[test]
fn rtl_overflow_preserves_the_aligned_glyph_origin() {
    let mut fonts = AssetBundle::new();
    fonts
        .add_font_bytes(include_bytes!("../vendor/blitz-dom/assets/moz-bullet-font.otf").to_vec())
        .unwrap();

    // The bullet advances 574/1024 em, or 7.84765625 px here. The right
    // edge stays at 32 px as the box moves through the fit threshold.
    let print = |width: f32| {
        let margin = 32.0 - width;
        let html = format!(
            "<!doctype html><style>@page{{margin:0;size:200px 100px}}\
             body{{margin:0;font:14px Bullet}}\
             div{{direction:rtl;width:{width}px;margin-left:{margin}px}}</style><div>•</div>"
        );
        render(&html, fonts.clone()).unwrap()
    };
    let expected = print(9.0);
    assert!(support::objects(&expected).windows(9).any(|p| p == b"/FontFile"));
    for width in [7.75, 7.8125, 7.84375, 7.859375, 8.0] {
        assert!(print(width) == expected, "shifted at width {width}");
    }
}

#[test]
fn descending_clusters_keep_one_logical_source_and_map_the_advancing_glyph() {
    use krilla::{Document, SerializeSettings, geom::Point, text::{Font, GlyphId, KrillaGlyph}};

    // A synthetic detached mark precedes its base in visual order. The
    // existing test face supplies outlines only. No system fallback needed.
    let font = Font::new(include_bytes!("support/pairs.ttf").to_vec().into(), 0).unwrap();
    let glyph = |id, range, advance| KrillaGlyph {
        glyph_id: GlyphId::new(id),
        text_range: range,
        x_advance: advance,
        x_offset: 0.,
        y_offset: 0.,
        y_advance: 0.,
        location: None,
    };
    let text = "بنِ";
    let mut pdf = Document::new_with(SerializeSettings {
        compress_content_streams: false,
        ..Default::default()
    });
    {
        let mut page = pdf.start_page();
        let mut surface = page.surface();
        surface.draw_glyphs(
            Point::from_xy(50., 80.),
            &[glyph(1, 2..6, 0.), glyph(2, 2..6, 0.6), glyph(3, 0..2, 0.6)],
            font, text, 14., false,
        );
    }
    let pdf = pdf.finish().unwrap();
    let ops = String::from_utf8_lossy(&pdf);
    assert_eq!(ops.matches("/ActualText").count(), 1);
    assert!(ops.contains("/ActualText <FEFF062806460650>"));
    assert!(ops.contains("<0002> <0003> [<06460650><0628>]"), "{}", ops.lines().filter(|s|s.contains("<06")).collect::<String>());
}

#[test]
fn visual_runs_share_logical_text_only_within_one_line() {
    use krilla::{
        Document, SerializeSettings,
        geom::Point,
        text::{Font, GlyphId, KrillaGlyph},
    };
    let font = Font::new(include_bytes!("support/pairs.ttf").to_vec().into(), 0).unwrap();
    let glyph = |id, range| KrillaGlyph {
        glyph_id: GlyphId::new(id),
        text_range: range,
        x_advance: 0.6,
        x_offset: 0.,
        y_offset: 0.,
        y_advance: 0.,
        location: None,
    };
    let mut pdf = Document::new_with(SerializeSettings {
        compress_content_streams: false,
        ..Default::default()
    });
    {
        let mut page = pdf.start_page();
        let mut surface = page.surface();
        for (i, text) in ["بن 12", "بن ١٢"].iter().enumerate() {
            let baseline = 40. + i as f32 * 24.;
            let middle = 5 + text[5..].chars().next().unwrap().len_utf8();
            surface.start_logical_line(text, 2);
            surface.draw_glyphs(
                Point::from_xy(40., baseline),
                &[glyph(1, 5..middle), glyph(2, middle..text.len())],
                font.clone(), text, 12., false,
            );
            surface.draw_glyphs(
                Point::from_xy(55., baseline),
                &[glyph(3, 4..5), glyph(4, 2..4), glyph(5, 0..2)],
                font.clone(), text, 12., false,
            );
            surface.end_logical_line();
        }
        surface.draw_glyphs(
            Point::from_xy(55., 88.),
            &[glyph(6, 2..4), glyph(7, 0..2)],
            font.clone(), "تب", 12., false,
        );
        // This run skips the middle character. It must not claim that
        // character or inherit the previous line's replacement span.
        surface.draw_glyphs(
            Point::from_xy(55., 112.),
            &[glyph(6, 4..6), glyph(7, 0..2)],
            font, "تنب", 12., false,
        );
    }
    let pdf = pdf.finish().unwrap();
    let ops = String::from_utf8_lossy(&pdf);
    // The contiguous third run now gets its own source, including when
    // the font shapes every cluster as a single glyph.
    assert_eq!(ops.matches("/ActualText").count(), 3);
    assert_eq!(ops.matches("/ActualText <FEFF062A0628>").count(), 1);
    assert!(!ops.contains("/ActualText <FEFF062A06460628>"));
    assert!(ops.contains("/ActualText <FEFF06280646002000310032>"));
    assert!(ops.contains("/ActualText <FEFF06280646002006610662>"));
    assert_eq!(ops.matches("/ReversedChars").count(), 1);
}

#[test]
fn one_outline_can_have_several_logical_readings() {
    use krilla::{Document, SerializeSettings, geom::Point, text::{Font, GlyphId, KrillaGlyph}};
    let font = Font::new(include_bytes!("support/pairs.ttf").to_vec().into(), 0).unwrap();
    let glyph = |id, range, advance| KrillaGlyph {
        glyph_id: GlyphId::new(id),
        text_range: range,
        x_advance: advance,
        x_offset: 0.,
        y_offset: 0.,
        y_advance: 0.,
        location: None,
    };
    let mut pdf = Document::new_with(SerializeSettings {
        compress_content_streams: false,
        ..Default::default()
    });
    // A base plus a distinct dot can represent either letter. A third
    // outline introduced later must not inherit the alias's width or CID.
    for text in ["بن", "نت", "بن", "نت"] {
        let mut page = pdf.start_page();
        let mut surface = page.surface();
        let trailing = if text == "بن" { 3 } else { 4 };
        surface.draw_glyphs(
            Point::from_xy(50., 80.),
            &[glyph(1, 2..4, 0.), glyph(2, 2..4, 0.6), glyph(trailing, 0..2, 0.6)],
            font.clone(), text, 14., false,
        );
    }
    let pdf = pdf.finish().unwrap();
    let ops = String::from_utf8_lossy(&pdf);
    assert_eq!(ops.matches("/CIDToGIDMap").count(), 1);
    assert!(!ops.contains("/CIDToGIDMap /Identity"));
    assert!(ops.contains("<0002> <0005> [<0646><0628><062A><0646>]"));
    assert_eq!(ops.matches("/ActualText").count(), 4);
}
